//! Pure sans-I/O RTMP 1.0 + Enhanced-RTMP egress publisher client.
//!
//! [`RtmpPublisher`] implements the client (publishing) side of RTMP 1.0 and Enhanced-RTMP so
//! callers can push live streams directly to YouTube Live, Twitch, MediaMTX, NGINX-RTMP, or
//! [`crate::rtmp::RtmpIngest`] servers. For RTMPS, the caller wraps the underlying TCP stream
//! in TLS and feeds decrypted bytes into [`RtmpPublisher::feed`] and encrypts bytes returned
//! by [`RtmpPublisher::poll_transmit`].
//!
//! Handshake & command sequence:
//! 1. `C0` + `C1` -> receives `S0` + `S1` + `S2` -> sends `C2`
//! 2. `SetChunkSize` + `connect(app, tcUrl)` -> awaits `_result` (`NetConnection.Connect.Success`)
//! 3. `releaseStream(stream_key)` + `FCPublish(stream_key)` + `createStream()` -> awaits `_result` (`stream_id`)
//! 4. `publish(stream_key, "live")` -> awaits `onStatus` (`NetStream.Publish.Start`)
//! 5. Optional `@setDataFrame`/`onMetaData` + FLV / Enhanced-RTMP video & audio tags (H.264,
//!    H.265/HEVC, AV1, VP9, AAC, Opus).

use std::collections::{HashMap, VecDeque};

use bytes::{BufMut, Bytes, BytesMut};

use crate::IngestCodec;
use crate::error::{IngestError, Result};
use crate::rtmp::{
    Amf0Value, DEFAULT_CHUNK_SIZE, HANDSHAKE_BLOCK_SIZE, RTMP_VERSION, decode_amf0_sequence,
    encode_amf0, write_rtmp_message,
};

/// Default outbound chunk size negotiated by [`RtmpPublisher`].
pub const DEFAULT_PUBLISHER_CHUNK_SIZE: usize = 4096;

/// Maximum inbound RTMP message payload accepted from the server (4 MiB).
const MAX_SERVER_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

const MSG_SET_CHUNK_SIZE: u8 = 1;
const MSG_ABORT: u8 = 2;
const MSG_ACK: u8 = 3;
const MSG_USER_CONTROL: u8 = 4;
const MSG_WINDOW_ACK_SIZE: u8 = 5;
const MSG_SET_PEER_BANDWIDTH: u8 = 6;
const MSG_AUDIO: u8 = 8;
const MSG_VIDEO: u8 = 9;
const MSG_DATA_AMF0: u8 = 18;
const MSG_COMMAND_AMF3: u8 = 17;
const MSG_COMMAND_AMF0: u8 = 20;

/// Lifecycle state of an [`RtmpPublisher`] client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpPublisherState {
    /// Initial state before [`RtmpPublisher::start`] has been called.
    Init,
    /// `C0` + `C1` sent; waiting for `S0` + `S1` + `S2` from server.
    WaitS0S1S2,
    /// `C2`, `SetChunkSize`, and `connect` sent; waiting for `_result`.
    Connecting,
    /// `releaseStream`, `FCPublish`, and `createStream` sent; waiting for stream ID `_result`.
    CreatingStream,
    /// `publish` sent on the allocated stream ID; waiting for `onStatus` `NetStream.Publish.Start`.
    WaitPublishStart,
    /// Actively publishing media tags.
    Publishing,
    /// Session closed cleanly.
    Closed,
}

impl RtmpPublisherState {
    const fn name(self) -> &'static str {
        match self {
            Self::Init => "Init",
            Self::WaitS0S1S2 => "WaitS0S1S2",
            Self::Connecting => "Connecting",
            Self::CreatingStream => "CreatingStream",
            Self::WaitPublishStart => "WaitPublishStart",
            Self::Publishing => "Publishing",
            Self::Closed => "Closed",
        }
    }
}

/// Events emitted by [`RtmpPublisher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtmpPublisherEvent {
    /// RTMP `connect` succeeded (`NetConnection.Connect.Success`).
    Connected,
    /// RTMP `publish` succeeded (`NetStream.Publish.Start`); caller may now push media frames.
    PublishStarted {
        /// Message stream ID allocated by `createStream`.
        stream_id: u32,
    },
    /// Server reported an informational or error `onStatus` message.
    ServerStatus {
        /// Status code string (e.g. `"NetStream.Publish.Start"`).
        code: String,
        /// Human-readable status description.
        description: String,
    },
    /// Publisher session closed.
    Closed,
}

/// Stream metadata sent via `@setDataFrame` / `onMetaData` (RTMP AMF0 data message type 18).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RtmpStreamMetadata {
    /// Encoded video width in pixels.
    pub width: Option<u32>,
    /// Encoded video height in pixels.
    pub height: Option<u32>,
    /// Target video frame rate in frames per second.
    pub framerate: Option<f64>,
    /// Target video bitrate in kbps.
    pub videodatarate_kbps: Option<f64>,
    /// Target audio bitrate in kbps.
    pub audiodatarate_kbps: Option<f64>,
    /// Audio sample rate in Hz (e.g. `48_000`).
    pub audiosamplerate: Option<u32>,
    /// Audio sample bit depth (typically `16`).
    pub audiosamplesize: Option<u16>,
    /// Whether the audio track is stereo.
    pub stereo: Option<bool>,
    /// Optional video codec ID or FourCC code.
    pub videocodecid: Option<f64>,
    /// Optional audio codec ID or FourCC code.
    pub audiocodecid: Option<f64>,
}

#[derive(Debug, Default)]
struct InboundChunkState {
    timestamp: u32,
    timestamp_delta: u32,
    message_length: u32,
    message_type_id: u8,
    message_stream_id: u32,
    has_extended_timestamp: bool,
    delta_mode: bool,
    buffer: BytesMut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RtmpPublisherPhase {
    Init,
    WaitS0S1S2,
    Connecting,
    CreatingStream,
    WaitPublishStart { stream_id: u32 },
    Publishing { stream_id: u32 },
    Closed,
}

impl RtmpPublisherPhase {
    const fn state(self) -> RtmpPublisherState {
        match self {
            Self::Init => RtmpPublisherState::Init,
            Self::WaitS0S1S2 => RtmpPublisherState::WaitS0S1S2,
            Self::Connecting => RtmpPublisherState::Connecting,
            Self::CreatingStream => RtmpPublisherState::CreatingStream,
            Self::WaitPublishStart { .. } => RtmpPublisherState::WaitPublishStart,
            Self::Publishing { .. } => RtmpPublisherState::Publishing,
            Self::Closed => RtmpPublisherState::Closed,
        }
    }
}

/// Sans-I/O RTMP 1.0 + Enhanced-RTMP egress publisher client.
#[derive(Debug)]
pub struct RtmpPublisher {
    app: String,
    stream_key: String,
    tc_url: String,
    phase: RtmpPublisherPhase,
    in_chunk_size: usize,
    out_chunk_size: usize,
    desired_out_chunk_size: usize,
    connect_tx_id: f64,
    create_stream_tx_id: f64,
    fourcc_list: Vec<String>,
    chunks: HashMap<u32, InboundChunkState>,
    recv_buf: BytesMut,
    transmit_queue: VecDeque<Bytes>,
    events: VecDeque<RtmpPublisherEvent>,
}

impl RtmpPublisher {
    /// Creates a new [`RtmpPublisher`] targeting application `app` and stream key `stream_key`.
    #[must_use]
    pub fn new(app: impl Into<String>, stream_key: impl Into<String>) -> Self {
        let app = app.into();
        let stream_key = stream_key.into();
        let tc_url = format!("rtmp://localhost/{app}");
        Self {
            app,
            stream_key,
            tc_url,
            phase: RtmpPublisherPhase::Init,
            in_chunk_size: DEFAULT_CHUNK_SIZE,
            out_chunk_size: DEFAULT_CHUNK_SIZE,
            desired_out_chunk_size: DEFAULT_PUBLISHER_CHUNK_SIZE,
            connect_tx_id: 1.0,
            create_stream_tx_id: 4.0,
            fourcc_list: vec![
                "avc1".to_string(),
                "hvc1".to_string(),
                "av01".to_string(),
                "vp09".to_string(),
                "Opus".to_string(),
                "mp4a".to_string(),
            ],
            chunks: HashMap::new(),
            recv_buf: BytesMut::new(),
            transmit_queue: VecDeque::new(),
            events: VecDeque::new(),
        }
    }

    /// Parses an `rtmp://host[:port]/app/stream_key` or `rtmps://host[:port]/app/stream_key` URL.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::InvalidUrl`] if the URL scheme, host, app, or stream key is missing.
    pub fn from_url(url: &str) -> Result<Self> {
        let lower = url.to_ascii_lowercase();
        let (scheme, rest) = if lower.starts_with("rtmps://") {
            ("rtmps://", &url["rtmps://".len()..])
        } else if lower.starts_with("rtmp://") {
            ("rtmp://", &url["rtmp://".len()..])
        } else {
            return Err(IngestError::InvalidUrl {
                url: url.to_string(),
                reason: "expected rtmp:// or rtmps:// scheme",
            });
        };

        let Some((host, path)) = rest.split_once('/') else {
            return Err(IngestError::InvalidUrl {
                url: url.to_string(),
                reason: "missing /app/stream_key path",
            });
        };
        if host.is_empty() {
            return Err(IngestError::InvalidUrl {
                url: url.to_string(),
                reason: "missing host in RTMP URL",
            });
        }
        let Some((app, key)) = path.split_once('/') else {
            return Err(IngestError::InvalidUrl {
                url: url.to_string(),
                reason: "missing stream key after application name",
            });
        };
        if app.is_empty() || key.is_empty() {
            return Err(IngestError::InvalidUrl {
                url: url.to_string(),
                reason: "application name and stream key must be non-empty",
            });
        }

        let tc_url = format!("{scheme}{host}/{app}");
        Ok(Self::new(app, key).with_tc_url(tc_url))
    }

    /// Overrides the `tcUrl` property sent in the RTMP `connect` command object.
    #[must_use]
    pub fn with_tc_url(mut self, tc_url: impl Into<String>) -> Self {
        self.tc_url = tc_url.into();
        self
    }

    /// Configures the outbound RTMP chunk size advertised via `SetChunkSize` after handshake.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::RtmpChunkSizeOutOfRange`] if `size` is 0 or exceeds `0x0100_0000`.
    pub fn with_out_chunk_size(mut self, size: usize) -> Result<Self> {
        if size == 0 || size > 0x0100_0000 {
            return Err(IngestError::RtmpChunkSizeOutOfRange { size: size as u32 });
        }
        self.desired_out_chunk_size = size;
        Ok(self)
    }

    /// Returns the current [`RtmpPublisherState`].
    #[must_use]
    pub const fn state(&self) -> RtmpPublisherState {
        self.phase.state()
    }

    /// Returns the negotiated RTMP message stream ID once `createStream` completes (`0` before).
    #[must_use]
    pub const fn stream_id(&self) -> u32 {
        match self.phase {
            RtmpPublisherPhase::WaitPublishStart { stream_id }
            | RtmpPublisherPhase::Publishing { stream_id } => stream_id,
            RtmpPublisherPhase::Init
            | RtmpPublisherPhase::WaitS0S1S2
            | RtmpPublisherPhase::Connecting
            | RtmpPublisherPhase::CreatingStream
            | RtmpPublisherPhase::Closed => 0,
        }
    }

    /// Returns the application name.
    #[must_use]
    pub fn app(&self) -> &str {
        &self.app
    }

    /// Returns the stream key.
    #[must_use]
    pub fn stream_key(&self) -> &str {
        &self.stream_key
    }

    /// Initiates the RTMP handshake by queueing `C0` (version 3) + `C1` (1536 bytes).
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::InvalidState`] if not in [`RtmpPublisherState::Init`].
    pub fn start(&mut self) -> Result<()> {
        if self.phase != RtmpPublisherPhase::Init {
            return Err(IngestError::InvalidState {
                expected: "Init",
                actual: self.state().name(),
            });
        }

        let mut c0c1 = BytesMut::with_capacity(1 + HANDSHAKE_BLOCK_SIZE);
        c0c1.put_u8(RTMP_VERSION);
        c0c1.put_u32(0); // timestamp
        c0c1.put_u32(0); // zero
        for i in 0..(HANDSHAKE_BLOCK_SIZE - 8) {
            c0c1.put_u8(((i.wrapping_mul(29).wrapping_add(13)) & 0xFF) as u8);
        }

        self.transmit_queue.push_back(c0c1.freeze());
        self.phase = RtmpPublisherPhase::WaitS0S1S2;
        Ok(())
    }

    /// Feeds raw incoming TCP (or decrypted TLS) bytes from the RTMP server.
    ///
    /// Supports arbitrary TCP segmentation across handshake and chunked AMF0 responses.
    pub fn feed(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() || self.phase == RtmpPublisherPhase::Closed {
            return Ok(());
        }
        self.recv_buf.extend_from_slice(data);

        loop {
            match self.phase {
                RtmpPublisherPhase::WaitS0S1S2 => {
                    if !self.process_s0_s1_s2()? {
                        break;
                    }
                }
                RtmpPublisherPhase::Connecting
                | RtmpPublisherPhase::CreatingStream
                | RtmpPublisherPhase::WaitPublishStart { .. }
                | RtmpPublisherPhase::Publishing { .. } => {
                    if !self.try_read_chunk()? {
                        break;
                    }
                }
                RtmpPublisherPhase::Init | RtmpPublisherPhase::Closed => break,
            }
        }
        Ok(())
    }

    /// Returns the next outbound byte buffer ready to write to the TCP/TLS socket.
    pub fn poll_transmit(&mut self) -> Option<Bytes> {
        self.transmit_queue.pop_front()
    }

    /// Returns the next [`RtmpPublisherEvent`] emitted by the publisher.
    pub fn poll_event(&mut self) -> Option<RtmpPublisherEvent> {
        self.events.pop_front()
    }

    /// Sends `@setDataFrame` / `onMetaData` stream metadata (AMF0 Data Message type 18).
    ///
    /// # Errors
    ///
    /// Fails if not in [`RtmpPublisherState::Publishing`].
    pub fn send_metadata(&mut self, meta: &RtmpStreamMetadata) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut props = Vec::new();
        if let Some(w) = meta.width {
            props.push(("width".into(), Amf0Value::Number(f64::from(w))));
        }
        if let Some(h) = meta.height {
            props.push(("height".into(), Amf0Value::Number(f64::from(h))));
        }
        if let Some(fps) = meta.framerate {
            props.push(("framerate".into(), Amf0Value::Number(fps)));
        }
        if let Some(vbr) = meta.videodatarate_kbps {
            props.push(("videodatarate".into(), Amf0Value::Number(vbr)));
        }
        if let Some(abr) = meta.audiodatarate_kbps {
            props.push(("audiodatarate".into(), Amf0Value::Number(abr)));
        }
        if let Some(sr) = meta.audiosamplerate {
            props.push(("audiosamplerate".into(), Amf0Value::Number(f64::from(sr))));
        }
        if let Some(ss) = meta.audiosamplesize {
            props.push(("audiosamplesize".into(), Amf0Value::Number(f64::from(ss))));
        }
        if let Some(stereo) = meta.stereo {
            props.push(("stereo".into(), Amf0Value::Boolean(stereo)));
        }
        if let Some(vc) = meta.videocodecid {
            props.push(("videocodecid".into(), Amf0Value::Number(vc)));
        }
        if let Some(ac) = meta.audiocodecid {
            props.push(("audiocodecid".into(), Amf0Value::Number(ac)));
        }

        let mut body = BytesMut::new();
        encode_amf0(&Amf0Value::String("@setDataFrame".into()), &mut body);
        encode_amf0(&Amf0Value::String("onMetaData".into()), &mut body);
        encode_amf0(&Amf0Value::EcmaArray(props), &mut body);

        let wire = write_rtmp_message(4, 0, MSG_DATA_AMF0, stream_id, &body, self.out_chunk_size);
        self.transmit_queue.push_back(wire);
        Ok(())
    }

    /// Sends a legacy FLV H.264/AVC sequence header carrying an `AVCDecoderConfigurationRecord` (`avcC`).
    pub fn send_h264_sequence_header(&mut self, avcc: &[u8]) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut tag = BytesMut::with_capacity(5 + avcc.len());
        tag.put_u8(0x17); // keyframe (1) | AVC (7)
        tag.put_u8(0x00); // AVCPacketType = SequenceHeader
        tag.extend_from_slice(&[0x00, 0x00, 0x00]); // CTS = 0
        tag.extend_from_slice(avcc);
        self.send_video_tag(stream_id, 0, &tag);
        Ok(())
    }

    /// Sends a legacy FLV H.264/AVC video frame carrying length-prefixed AVCC NALUs.
    pub fn send_h264_frame(
        &mut self,
        timestamp_ms: u32,
        cts_ms: i32,
        is_keyframe: bool,
        avcc_nalus: &[u8],
    ) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut tag = BytesMut::with_capacity(5 + avcc_nalus.len());
        tag.put_u8(if is_keyframe { 0x17 } else { 0x27 });
        tag.put_u8(0x01); // AVCPacketType = NALU
        write_i24_be(cts_ms, &mut tag);
        tag.extend_from_slice(avcc_nalus);
        self.send_video_tag(stream_id, timestamp_ms, &tag);
        Ok(())
    }

    /// Sends an Enhanced-RTMP video `SequenceStart` tag with the 4-byte FourCC (`hvc1`, `av01`,
    /// `vp09`, or `avc1`) and codec configuration record (`hvcC`, `av1C`, `vpcC`, `avcC`).
    pub fn send_enhanced_video_sequence_header(
        &mut self,
        codec: IngestCodec,
        config: &[u8],
    ) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let fourcc = video_fourcc(codec)?;
        let mut tag = BytesMut::with_capacity(5 + config.len());
        // isExHeader=1 (0x80) | frameType=1 (keyframe, 0x10) | packetType=0 (SequenceStart)
        tag.put_u8(0x90);
        tag.extend_from_slice(&fourcc);
        tag.extend_from_slice(config);
        self.send_video_tag(stream_id, 0, &tag);
        Ok(())
    }

    /// Sends an Enhanced-RTMP coded video frame (`CodedFrames` when `cts_ms` is `Some` for
    /// H.264/HEVC, or `CodedFramesX` when `cts_ms` is `None` or for AV1/VP9).
    pub fn send_enhanced_video_frame(
        &mut self,
        codec: IngestCodec,
        timestamp_ms: u32,
        cts_ms: Option<i32>,
        is_keyframe: bool,
        payload: &[u8],
    ) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let fourcc = video_fourcc(codec)?;
        let frame_type: u8 = if is_keyframe { 1 } else { 2 };
        let use_cts = matches!(codec, IngestCodec::H264 | IngestCodec::H265) && cts_ms.is_some();
        let packet_type: u8 = if use_cts { 1 } else { 3 }; // CodedFrames vs CodedFramesX

        let mut tag = BytesMut::with_capacity(8 + payload.len());
        tag.put_u8(0x80 | (frame_type << 4) | packet_type);
        tag.extend_from_slice(&fourcc);
        if let Some(cts) = cts_ms
            && use_cts
        {
            write_i24_be(cts, &mut tag);
        }
        tag.extend_from_slice(payload);
        self.send_video_tag(stream_id, timestamp_ms, &tag);
        Ok(())
    }

    /// Sends a legacy FLV AAC `AudioSpecificConfig` sequence header (`0xAF 0x00`).
    pub fn send_aac_sequence_header(&mut self, audio_specific_config: &[u8]) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut tag = BytesMut::with_capacity(2 + audio_specific_config.len());
        tag.put_u8(0xAF); // SoundFormat=10 (AAC), 44/48kHz, 16-bit, stereo
        tag.put_u8(0x00); // AACPacketType = SequenceHeader
        tag.extend_from_slice(audio_specific_config);
        self.send_audio_tag(stream_id, 0, &tag);
        Ok(())
    }

    /// Sends a legacy FLV raw AAC frame (`0xAF 0x01`).
    pub fn send_aac_frame(&mut self, timestamp_ms: u32, raw_aac: &[u8]) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut tag = BytesMut::with_capacity(2 + raw_aac.len());
        tag.put_u8(0xAF);
        tag.put_u8(0x01); // AACPacketType = Raw
        tag.extend_from_slice(raw_aac);
        self.send_audio_tag(stream_id, timestamp_ms, &tag);
        Ok(())
    }

    /// Sends an Enhanced-RTMP Opus `SequenceStart` audio tag (`soundFormat=9`, FourCC `"Opus"`).
    pub fn send_opus_sequence_header(&mut self, opus_head: &[u8]) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut tag = BytesMut::with_capacity(5 + opus_head.len());
        tag.put_u8(0x90); // soundFormat=9 (ExHeader) | packetType=0 (SequenceStart)
        tag.extend_from_slice(b"Opus");
        tag.extend_from_slice(opus_head);
        self.send_audio_tag(stream_id, 0, &tag);
        Ok(())
    }

    /// Sends an Enhanced-RTMP Opus `CodedFrames` audio tag (`soundFormat=9`, FourCC `"Opus"`).
    pub fn send_opus_frame(&mut self, timestamp_ms: u32, opus_payload: &[u8]) -> Result<()> {
        let stream_id = self.require_publishing()?;
        let mut tag = BytesMut::with_capacity(5 + opus_payload.len());
        tag.put_u8(0x91); // soundFormat=9 (ExHeader) | packetType=1 (CodedFrames)
        tag.extend_from_slice(b"Opus");
        tag.extend_from_slice(opus_payload);
        self.send_audio_tag(stream_id, timestamp_ms, &tag);
        Ok(())
    }

    /// Sends `FCUnpublish` and `deleteStream` and transitions to [`RtmpPublisherState::Closed`].
    pub fn close(&mut self) -> Result<()> {
        if self.phase == RtmpPublisherPhase::Closed {
            return Ok(());
        }
        if let RtmpPublisherPhase::Publishing { stream_id }
        | RtmpPublisherPhase::WaitPublishStart { stream_id } = self.phase
        {
            self.send_amf0_command(
                3,
                0,
                &[
                    Amf0Value::String("FCUnpublish".into()),
                    Amf0Value::Number(0.0),
                    Amf0Value::Null,
                    Amf0Value::String(self.stream_key.clone()),
                ],
            );
            self.send_amf0_command(
                3,
                0,
                &[
                    Amf0Value::String("deleteStream".into()),
                    Amf0Value::Number(0.0),
                    Amf0Value::Null,
                    Amf0Value::Number(f64::from(stream_id)),
                ],
            );
        }
        self.phase = RtmpPublisherPhase::Closed;
        self.events.push_back(RtmpPublisherEvent::Closed);
        Ok(())
    }

    fn require_publishing(&self) -> Result<u32> {
        match self.phase {
            RtmpPublisherPhase::Publishing { stream_id } => Ok(stream_id),
            _ => Err(IngestError::InvalidState {
                expected: "Publishing",
                actual: self.state().name(),
            }),
        }
    }

    fn send_video_tag(&mut self, stream_id: u32, timestamp_ms: u32, tag: &[u8]) {
        let wire = write_rtmp_message(
            6,
            timestamp_ms,
            MSG_VIDEO,
            stream_id,
            tag,
            self.out_chunk_size,
        );
        self.transmit_queue.push_back(wire);
    }

    fn send_audio_tag(&mut self, stream_id: u32, timestamp_ms: u32, tag: &[u8]) {
        let wire = write_rtmp_message(
            4,
            timestamp_ms,
            MSG_AUDIO,
            stream_id,
            tag,
            self.out_chunk_size,
        );
        self.transmit_queue.push_back(wire);
    }

    fn process_s0_s1_s2(&mut self) -> Result<bool> {
        let needed = 1 + HANDSHAKE_BLOCK_SIZE * 2;
        if self.recv_buf.len() < needed {
            return Ok(false);
        }
        let s0 = self.recv_buf[0];
        if s0 != RTMP_VERSION {
            return Err(IngestError::RtmpUnsupportedVersion { version: s0 });
        }
        let raw = self.recv_buf.split_to(needed);
        let s1 = &raw[1..1 + HANDSHAKE_BLOCK_SIZE];

        // Send C2 echoing S1 timestamp, zero, and S1 random bytes.
        let mut c2 = BytesMut::with_capacity(HANDSHAKE_BLOCK_SIZE);
        c2.extend_from_slice(&s1[..4]);
        c2.put_u32(0);
        c2.extend_from_slice(&s1[8..HANDSHAKE_BLOCK_SIZE]);
        self.transmit_queue.push_back(c2.freeze());

        // Advertise outbound SetChunkSize and immediately send `connect`.
        let set_cs = write_rtmp_message(
            2,
            0,
            MSG_SET_CHUNK_SIZE,
            0,
            &(self.desired_out_chunk_size as u32).to_be_bytes(),
            self.out_chunk_size,
        );
        self.transmit_queue.push_back(set_cs);
        self.out_chunk_size = self.desired_out_chunk_size;

        let fourcc_arr: Vec<Amf0Value> = self
            .fourcc_list
            .iter()
            .map(|c| Amf0Value::String(c.clone()))
            .collect();
        let connect_obj = Amf0Value::Object(vec![
            ("app".into(), Amf0Value::String(self.app.clone())),
            ("type".into(), Amf0Value::String("nonprivate".into())),
            ("flashVer".into(), Amf0Value::String("FMLE/3.0".into())),
            ("tcUrl".into(), Amf0Value::String(self.tc_url.clone())),
            ("fpad".into(), Amf0Value::Boolean(false)),
            ("objectEncoding".into(), Amf0Value::Number(0.0)),
            ("fourCcList".into(), Amf0Value::StrictArray(fourcc_arr)),
        ]);
        self.send_amf0_command(
            3,
            0,
            &[
                Amf0Value::String("connect".into()),
                Amf0Value::Number(self.connect_tx_id),
                connect_obj,
            ],
        );

        self.phase = RtmpPublisherPhase::Connecting;
        Ok(true)
    }

    fn try_read_chunk(&mut self) -> Result<bool> {
        let len = self.recv_buf.len();
        if len < 1 {
            return Ok(false);
        }

        let b0 = self.recv_buf[0];
        let fmt = (b0 >> 6) & 0x03;
        let csid_low = b0 & 0x3F;

        let (csid, mut pos) = match csid_low {
            0 => {
                if len < 2 {
                    return Ok(false);
                }
                (64 + u32::from(self.recv_buf[1]), 2usize)
            }
            1 => {
                if len < 3 {
                    return Ok(false);
                }
                (
                    64 + u32::from(self.recv_buf[1]) + u32::from(self.recv_buf[2]) * 256,
                    3usize,
                )
            }
            other => (u32::from(other), 1usize),
        };

        let prev_exists = self.chunks.contains_key(&csid);
        if fmt != 0 && !prev_exists {
            return Err(IngestError::RtmpMalformedChunk {
                reason: "compressed server chunk header references unknown CSID",
            });
        }

        let (
            prev_ts,
            prev_delta,
            prev_msg_len,
            prev_type_id,
            prev_stream_id,
            prev_ext_ts,
            prev_delta_mode,
            prev_buffered,
        ) = self
            .chunks
            .get(&csid)
            .map_or((0, 0, 0, 0, 0, false, false, 0), |s| {
                (
                    s.timestamp,
                    s.timestamp_delta,
                    s.message_length,
                    s.message_type_id,
                    s.message_stream_id,
                    s.has_extended_timestamp,
                    s.delta_mode,
                    s.buffer.len(),
                )
            });

        let (
            timestamp,
            timestamp_delta,
            message_length,
            message_type_id,
            message_stream_id,
            has_extended_timestamp,
            delta_mode,
            reset_buffer,
        ) = match fmt {
            0 => {
                if len < pos + 11 {
                    return Ok(false);
                }
                let ts_raw = read_u24_be(&self.recv_buf[pos..pos + 3]);
                let msg_len = read_u24_be(&self.recv_buf[pos + 3..pos + 6]);
                let type_id = self.recv_buf[pos + 6];
                let stream_id = u32::from_le_bytes([
                    self.recv_buf[pos + 7],
                    self.recv_buf[pos + 8],
                    self.recv_buf[pos + 9],
                    self.recv_buf[pos + 10],
                ]);
                pos += 11;
                let has_ext = ts_raw == 0xFF_FFFF;
                let ts = if has_ext {
                    if len < pos + 4 {
                        return Ok(false);
                    }
                    let ext = u32::from_be_bytes([
                        self.recv_buf[pos],
                        self.recv_buf[pos + 1],
                        self.recv_buf[pos + 2],
                        self.recv_buf[pos + 3],
                    ]);
                    pos += 4;
                    ext
                } else {
                    ts_raw
                };
                (ts, 0, msg_len, type_id, stream_id, has_ext, false, true)
            }
            1 => {
                if len < pos + 7 {
                    return Ok(false);
                }
                let delta_raw = read_u24_be(&self.recv_buf[pos..pos + 3]);
                let msg_len = read_u24_be(&self.recv_buf[pos + 3..pos + 6]);
                let type_id = self.recv_buf[pos + 6];
                pos += 7;
                let has_ext = delta_raw == 0xFF_FFFF;
                let delta = if has_ext {
                    if len < pos + 4 {
                        return Ok(false);
                    }
                    let ext = u32::from_be_bytes([
                        self.recv_buf[pos],
                        self.recv_buf[pos + 1],
                        self.recv_buf[pos + 2],
                        self.recv_buf[pos + 3],
                    ]);
                    pos += 4;
                    ext
                } else {
                    delta_raw
                };
                (
                    prev_ts.wrapping_add(delta),
                    delta,
                    msg_len,
                    type_id,
                    prev_stream_id,
                    has_ext,
                    true,
                    true,
                )
            }
            2 => {
                if len < pos + 3 {
                    return Ok(false);
                }
                let delta_raw = read_u24_be(&self.recv_buf[pos..pos + 3]);
                pos += 3;
                let has_ext = delta_raw == 0xFF_FFFF;
                let delta = if has_ext {
                    if len < pos + 4 {
                        return Ok(false);
                    }
                    let ext = u32::from_be_bytes([
                        self.recv_buf[pos],
                        self.recv_buf[pos + 1],
                        self.recv_buf[pos + 2],
                        self.recv_buf[pos + 3],
                    ]);
                    pos += 4;
                    ext
                } else {
                    delta_raw
                };
                (
                    prev_ts.wrapping_add(delta),
                    delta,
                    prev_msg_len,
                    prev_type_id,
                    prev_stream_id,
                    has_ext,
                    true,
                    true,
                )
            }
            _ => {
                let mut ts = prev_ts;
                let mut delta = prev_delta;
                if prev_ext_ts {
                    if len < pos + 4 {
                        return Ok(false);
                    }
                    let ext = u32::from_be_bytes([
                        self.recv_buf[pos],
                        self.recv_buf[pos + 1],
                        self.recv_buf[pos + 2],
                        self.recv_buf[pos + 3],
                    ]);
                    pos += 4;
                    if prev_buffered == 0 {
                        if prev_delta_mode {
                            delta = ext;
                            ts = prev_ts.wrapping_add(delta);
                        } else {
                            ts = ext;
                        }
                    }
                } else if prev_buffered == 0 {
                    ts = prev_ts.wrapping_add(delta);
                }
                (
                    ts,
                    delta,
                    prev_msg_len,
                    prev_type_id,
                    prev_stream_id,
                    prev_ext_ts,
                    prev_delta_mode,
                    false,
                )
            }
        };

        let msg_len_usize = message_length as usize;
        if msg_len_usize > MAX_SERVER_MESSAGE_SIZE {
            return Err(IngestError::FrameTooLarge {
                size: msg_len_usize,
                limit: MAX_SERVER_MESSAGE_SIZE,
            });
        }

        let already = if reset_buffer { 0 } else { prev_buffered };
        let remaining = msg_len_usize.saturating_sub(already);
        let chunk_payload_len = remaining.min(self.in_chunk_size);
        if len < pos + chunk_payload_len {
            return Ok(false);
        }

        let _header = self.recv_buf.split_to(pos);
        let chunk_payload = self.recv_buf.split_to(chunk_payload_len);

        let entry = self.chunks.entry(csid).or_default();
        if reset_buffer {
            entry.buffer.clear();
        }
        entry.timestamp = timestamp;
        entry.timestamp_delta = timestamp_delta;
        entry.message_length = message_length;
        entry.message_type_id = message_type_id;
        entry.message_stream_id = message_stream_id;
        entry.has_extended_timestamp = has_extended_timestamp;
        entry.delta_mode = delta_mode;
        entry.buffer.extend_from_slice(&chunk_payload);

        if entry.buffer.len() >= msg_len_usize {
            let payload = entry.buffer.split_to(msg_len_usize).freeze();
            entry.buffer.clear();
            self.dispatch_server_message(message_type_id, payload)?;
        }

        Ok(true)
    }

    fn dispatch_server_message(&mut self, type_id: u8, payload: Bytes) -> Result<()> {
        match type_id {
            MSG_SET_CHUNK_SIZE => {
                if payload.len() < 4 {
                    return Err(IngestError::RtmpMalformedChunk {
                        reason: "server SetChunkSize payload shorter than 4 bytes",
                    });
                }
                let raw = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let size = raw & 0x7FFF_FFFF;
                if size == 0 || size > 0x0100_0000 {
                    return Err(IngestError::RtmpChunkSizeOutOfRange { size: raw });
                }
                self.in_chunk_size = size as usize;
            }
            MSG_ABORT => {
                if payload.len() >= 4 {
                    let csid = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    if let Some(st) = self.chunks.get_mut(&csid) {
                        st.buffer.clear();
                    }
                }
            }
            MSG_ACK | MSG_USER_CONTROL | MSG_WINDOW_ACK_SIZE | MSG_SET_PEER_BANDWIDTH => {}
            MSG_COMMAND_AMF0 => self.handle_server_command(&payload)?,
            MSG_COMMAND_AMF3 => {
                let body = if payload.first() == Some(&0) {
                    &payload[1..]
                } else {
                    &payload[..]
                };
                self.handle_server_command(body)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_server_command(&mut self, body: &[u8]) -> Result<()> {
        let values = decode_amf0_sequence(body)?;
        let Some(cmd) = values.first().and_then(Amf0Value::as_str) else {
            return Err(IngestError::RtmpAmfDecode {
                reason: "server RTMP command missing command name",
            });
        };
        let tx_id = values.get(1).and_then(Amf0Value::as_f64).unwrap_or(0.0);

        match cmd {
            "_result" => {
                if self.phase == RtmpPublisherPhase::Connecting
                    && (tx_id - self.connect_tx_id).abs() < f64::EPSILON
                {
                    self.events.push_back(RtmpPublisherEvent::Connected);
                    // Send releaseStream (tx 2), FCPublish (tx 3), and createStream (tx 4).
                    self.send_amf0_command(
                        3,
                        0,
                        &[
                            Amf0Value::String("releaseStream".into()),
                            Amf0Value::Number(2.0),
                            Amf0Value::Null,
                            Amf0Value::String(self.stream_key.clone()),
                        ],
                    );
                    self.send_amf0_command(
                        3,
                        0,
                        &[
                            Amf0Value::String("FCPublish".into()),
                            Amf0Value::Number(3.0),
                            Amf0Value::Null,
                            Amf0Value::String(self.stream_key.clone()),
                        ],
                    );
                    self.send_amf0_command(
                        3,
                        0,
                        &[
                            Amf0Value::String("createStream".into()),
                            Amf0Value::Number(self.create_stream_tx_id),
                            Amf0Value::Null,
                        ],
                    );
                    self.phase = RtmpPublisherPhase::CreatingStream;
                } else if self.phase == RtmpPublisherPhase::CreatingStream
                    && (tx_id - self.create_stream_tx_id).abs() < f64::EPSILON
                {
                    let allocated = values
                        .get(3)
                        .and_then(Amf0Value::as_f64)
                        .map_or(1u32, |n| (n.max(1.0)) as u32);

                    self.send_amf0_command(
                        8,
                        allocated,
                        &[
                            Amf0Value::String("publish".into()),
                            Amf0Value::Number(5.0),
                            Amf0Value::Null,
                            Amf0Value::String(self.stream_key.clone()),
                            Amf0Value::String("live".into()),
                        ],
                    );
                    self.phase = RtmpPublisherPhase::WaitPublishStart {
                        stream_id: allocated,
                    };
                }
            }
            "onStatus" => {
                let code = values
                    .get(3)
                    .and_then(|o| o.get_property("code"))
                    .and_then(Amf0Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let description = values
                    .get(3)
                    .and_then(|o| o.get_property("description"))
                    .and_then(Amf0Value::as_str)
                    .unwrap_or("")
                    .to_string();

                self.events.push_back(RtmpPublisherEvent::ServerStatus {
                    code: code.clone(),
                    description,
                });

                if code == "NetStream.Publish.Start"
                    && let RtmpPublisherPhase::WaitPublishStart { stream_id } = self.phase
                {
                    self.phase = RtmpPublisherPhase::Publishing { stream_id };
                    self.events
                        .push_back(RtmpPublisherEvent::PublishStarted { stream_id });
                }
            }
            "_error" => {
                let code = values
                    .get(3)
                    .and_then(|o| o.get_property("code"))
                    .and_then(Amf0Value::as_str)
                    .unwrap_or("NetConnection.Error")
                    .to_string();
                let description = values
                    .get(3)
                    .and_then(|o| o.get_property("description"))
                    .and_then(Amf0Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.events
                    .push_back(RtmpPublisherEvent::ServerStatus { code, description });
            }
            _ => {}
        }

        Ok(())
    }

    fn send_amf0_command(&mut self, csid: u32, stream_id: u32, values: &[Amf0Value]) {
        let mut body = BytesMut::new();
        for v in values {
            encode_amf0(v, &mut body);
        }
        let wire = write_rtmp_message(
            csid,
            0,
            MSG_COMMAND_AMF0,
            stream_id,
            &body,
            self.out_chunk_size,
        );
        self.transmit_queue.push_back(wire);
    }
}

fn video_fourcc(codec: IngestCodec) -> Result<[u8; 4]> {
    match codec {
        IngestCodec::H264 => Ok(*b"avc1"),
        IngestCodec::H265 => Ok(*b"hvc1"),
        IngestCodec::Av1 => Ok(*b"av01"),
        IngestCodec::Vp9 => Ok(*b"vp09"),
        other => Err(IngestError::RtmpUnsupportedCodec {
            codec_id: other.default_payload_type() as u32,
        }),
    }
}

fn read_u24_be(b: &[u8]) -> u32 {
    (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2])
}

fn write_i24_be(val: i32, out: &mut BytesMut) {
    let raw = val as u32;
    out.put_u8(((raw >> 16) & 0xFF) as u8);
    out.put_u8(((raw >> 8) & 0xFF) as u8);
    out.put_u8((raw & 0xFF) as u8);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IngestEvent;
    use crate::rtmp::{RtmpIngest, RtmpState};

    /// Pumps all queued outbound bytes between `RtmpPublisher` and `RtmpIngest` in small
    /// TCP chunks until quiescent.
    fn pump_loopback(client: &mut RtmpPublisher, server: &mut RtmpIngest) {
        for _ in 0..16 {
            let mut moved = false;
            while let Some(c2s) = client.poll_transmit() {
                moved = true;
                for chunk in c2s.chunks(37) {
                    server.feed(chunk).unwrap();
                }
            }
            while let Some(s2c) = server.poll_transmit() {
                moved = true;
                for chunk in s2c.chunks(41) {
                    client.feed(chunk).unwrap();
                }
            }
            if !moved {
                break;
            }
        }
    }

    #[test]
    fn rtmp_publisher_and_server_full_loopback_h264_and_opus() {
        let mut client = RtmpPublisher::from_url("rtmps://live.example.com:443/app/stream_key_99")
            .unwrap()
            .with_out_chunk_size(4096)
            .unwrap();
        let mut server = RtmpIngest::new();

        client.start().unwrap();
        assert_eq!(client.state(), RtmpPublisherState::WaitS0S1S2);

        pump_loopback(&mut client, &mut server);

        assert_eq!(client.state(), RtmpPublisherState::Publishing);
        assert_eq!(server.state(), RtmpState::Publishing);
        assert_eq!(server.app(), "app");
        assert_eq!(server.stream_key(), Some("stream_key_99"));

        // Verify publisher lifecycle events.
        let pub_events: Vec<_> = std::iter::from_fn(|| client.poll_event()).collect();
        assert!(pub_events.contains(&RtmpPublisherEvent::Connected));
        assert!(pub_events.contains(&RtmpPublisherEvent::PublishStarted { stream_id: 1 }));

        // Verify server emitted StreamPublished.
        assert_eq!(
            server.poll_event(),
            Some(IngestEvent::StreamPublished {
                app: "app".into(),
                stream_key: "stream_key_99".into(),
            })
        );

        // Send metadata + H.264 sequence header + H.264 IDR + Enhanced-RTMP Opus audio!
        client
            .send_metadata(&RtmpStreamMetadata {
                width: Some(1280),
                height: Some(720),
                framerate: Some(30.0),
                videodatarate_kbps: Some(2500.0),
                audiosamplerate: Some(48_000),
                stereo: Some(true),
                ..RtmpStreamMetadata::default()
            })
            .unwrap();

        let sps = [0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x01];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let mut avcc = vec![1, 0x42, 0xC0, 0x1F, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps);

        client.send_h264_sequence_header(&avcc).unwrap();
        let idr = [0x65, 0x88, 0x84, 0x21, 0x99];
        let mut avcc_frame = Vec::new();
        avcc_frame.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        avcc_frame.extend_from_slice(&idr);
        client.send_h264_frame(1000, 33, true, &avcc_frame).unwrap();

        client.send_opus_sequence_header(b"OpusHead...").unwrap();
        client
            .send_opus_frame(1000, &[0xFC, 0x11, 0x22, 0x33])
            .unwrap();

        pump_loopback(&mut client, &mut server);

        let srv_events: Vec<_> = std::iter::from_fn(|| server.poll_event()).collect();
        assert!(srv_events.iter().any(|e| matches!(
            e,
            IngestEvent::TrackDiscovered(t) if t.codec == IngestCodec::H264
        )));
        assert!(srv_events.iter().any(|e| matches!(
            e,
            IngestEvent::TrackDiscovered(t) if t.codec == IngestCodec::Opus
        )));
        let rtp_video_count = srv_events
            .iter()
            .filter(|e| matches!(e, IngestEvent::RtpPacket { track_id: 0, .. }))
            .count();
        assert_eq!(rtp_video_count, 3); // SPS + PPS + IDR

        let opus_pkt = srv_events.iter().find_map(|e| match e {
            IngestEvent::RtpPacket {
                track_id: 1,
                packet,
            } => Some(packet),
            _ => None,
        });
        assert_eq!(
            opus_pkt.unwrap().payload,
            Bytes::from_static(&[0xFC, 0x11, 0x22, 0x33])
        );

        // Clean close sends FCUnpublish + deleteStream -> server transitions to Closed.
        client.close().unwrap();
        pump_loopback(&mut client, &mut server);
        assert_eq!(client.state(), RtmpPublisherState::Closed);
        assert_eq!(server.state(), RtmpState::Closed);
    }

    #[test]
    fn rtmp_publisher_enhanced_hevc_and_av1_loopback() {
        for codec in [IngestCodec::H265, IngestCodec::Av1] {
            let mut client = RtmpPublisher::new("live", "ertmp");
            let mut server = RtmpIngest::new();
            client.start().unwrap();
            pump_loopback(&mut client, &mut server);
            let _ = std::iter::from_fn(|| server.poll_event()).count();

            client
                .send_enhanced_video_sequence_header(codec, &[0x01, 0x02, 0x03, 0x04])
                .unwrap();
            let cts = if codec == IngestCodec::H265 {
                Some(20)
            } else {
                None
            };
            client
                .send_enhanced_video_frame(codec, 500, cts, true, b"ENHANCED-FRAME")
                .unwrap();
            pump_loopback(&mut client, &mut server);

            let events: Vec<_> = std::iter::from_fn(|| server.poll_event()).collect();
            assert!(events.iter().any(|e| matches!(
                e,
                IngestEvent::TrackDiscovered(t) if t.codec == codec
            )));
            let rtp = events.iter().find_map(|e| match e {
                IngestEvent::RtpPacket { packet, .. } => Some(packet),
                _ => None,
            });
            assert_eq!(rtp.unwrap().payload, Bytes::from_static(b"ENHANCED-FRAME"));
        }
    }

    #[test]
    fn b3_publisher_stream_id_only_exists_after_create_stream() {
        let mut client = RtmpPublisher::new("live", "k");
        assert_eq!(client.stream_id(), 0);
        assert!(client.send_h264_frame(0, 0, true, b"frame").is_err());

        client.start().unwrap();
        assert_eq!(client.state(), RtmpPublisherState::WaitS0S1S2);
        assert_eq!(client.stream_id(), 0);

        let mut server = RtmpIngest::new();
        pump_loopback(&mut client, &mut server);
        assert_eq!(client.state(), RtmpPublisherState::Publishing);
        assert_eq!(client.stream_id(), 1);

        client.close().unwrap();
        assert_eq!(client.state(), RtmpPublisherState::Closed);
        assert_eq!(client.stream_id(), 0);
    }
}
