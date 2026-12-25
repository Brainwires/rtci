//! Sans-I/O Voice & Multimodal AI provider protocol adapters.
//!
//! Zero HTTP/WebSocket runtime dependencies and zero external JSON/base64 crates — every
//! adapter converts between typed PCM16/vision/tool frames and the exact wire JSON/binary
//! payloads expected by major realtime Voice AI providers, so any transport (`tokio-tungstenite`,
//! WebTransport, browser WebSocket, or mock test harness) can drive them deterministically:
//!
//! - [`OpenAiRealtimeAdapter`]: OpenAI Realtime API (`session.update`, `input_audio_buffer.append`
//!   24 kHz base64 PCM16, `input_audio_buffer.clear` + `response.cancel` barge-in, parsing
//!   `response.audio.delta`, `response.audio_transcript.delta`, `input_audio_buffer.speech_started`,
//!   and `response.function_call_arguments.done`).
//! - [`GeminiLiveAdapter`]: Google Gemini Multimodal Live API (`setup`, `realtimeInput` 16 kHz
//!   PCM16 audio + JPEG/video vision chunks, `toolResponse` / `clientContent`, parsing
//!   `serverContent.modelTurn`, `interrupted`, and `toolCall`).
//! - [`DeepgramAdapter`]: Deepgram Nova / Flux streaming STT (query params, LE PCM16 binary
//!   framing, `KeepAlive` / `Finalize` / `CloseStream`, parsing `Results`, `SpeechStarted`,
//!   `UtteranceEnd`).
//! - [`ElevenLabsAdapter`]: ElevenLabs streaming WebSocket TTS (BOS/text/EOS framing, parsing
//!   base64 audio chunks and `isFinal`).

use thiserror::Error;

/// Errors returned while decoding Voice AI provider wire frames.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum AdapterError {
    /// Wire payload had invalid JSON syntax.
    #[error("malformed JSON at byte {position}: {reason}")]
    MalformedJson {
        /// Byte offset where parsing failed.
        position: usize,
        /// Description of the syntax error.
        reason: &'static str,
    },
    /// Required JSON field was absent.
    #[error("missing required field `{0}`")]
    MissingField(&'static str),
    /// JSON field had an unexpected type or invalid encoding.
    #[error("invalid field `{field}`: {reason}")]
    InvalidField {
        /// Field name.
        field: &'static str,
        /// Explanation.
        reason: &'static str,
    },
    /// Base64 audio payload was malformed or had an odd byte count for PCM16.
    #[error("invalid base64 PCM16 payload")]
    InvalidBase64Audio,
}

// ===========================================================================
// 1. OpenAI Realtime API Adapter (24 kHz PCM16)
// ===========================================================================

/// Configuration sent in an OpenAI Realtime `session.update` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiSessionConfig {
    /// Voice identifier (e.g. `"alloy"`, `"verse"`, `"ash"`).
    pub voice: String,
    /// Optional system instructions prompt.
    pub instructions: Option<String>,
    /// Modalities enabled (default `["audio", "text"]`).
    pub modalities: Vec<String>,
    /// Input audio encoding format (default `"pcm16"` at 24 kHz).
    pub input_audio_format: String,
    /// Output audio encoding format (default `"pcm16"` at 24 kHz).
    pub output_audio_format: String,
    /// Enable server-side VAD (`server_vad`); set `false` when using local `rtci-audio` VAD.
    pub server_vad: bool,
}

impl Default for OpenAiSessionConfig {
    fn default() -> Self {
        Self {
            voice: "alloy".to_owned(),
            instructions: None,
            modalities: vec!["audio".to_owned(), "text".to_owned()],
            input_audio_format: "pcm16".to_owned(),
            output_audio_format: "pcm16".to_owned(),
            server_vad: false,
        }
    }
}

/// Parsed inbound server event from the OpenAI Realtime WebSocket API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAiServerEvent {
    /// `session.created` or `session.updated`.
    SessionUpdated {
        /// Server-assigned session identifier (may be empty if omitted).
        session_id: String,
    },
    /// `input_audio_buffer.speech_started` (server-side barge-in / onset signal).
    InputAudioBufferSpeechStarted {
        /// Offset in milliseconds within the input audio stream.
        audio_start_ms: u64,
        /// Associated conversation item ID.
        item_id: String,
    },
    /// `input_audio_buffer.speech_stopped`.
    InputAudioBufferSpeechStopped {
        /// Offset in milliseconds where speech stopped.
        audio_end_ms: u64,
        /// Associated conversation item ID.
        item_id: String,
    },
    /// `response.audio.delta` (or `response.output_audio.delta`): decoded 24 kHz mono PCM16.
    ResponseAudioDelta {
        /// Response identifier.
        response_id: String,
        /// Item identifier.
        item_id: String,
        /// Decoded little-endian 16-bit PCM samples at 24 kHz.
        pcm_24khz: Vec<i16>,
    },
    /// `response.audio_transcript.delta` (or `response.output_audio_transcript.delta`).
    ResponseAudioTranscriptDelta {
        /// Response identifier.
        response_id: String,
        /// Item identifier.
        item_id: String,
        /// Incremental assistant transcript text.
        delta: String,
    },
    /// `response.function_call_arguments.done`: completed tool call emitted by the model.
    ResponseFunctionCallArgumentsDone {
        /// Correlation ID echoed in `function_call_output`.
        call_id: String,
        /// Tool / function name.
        name: String,
        /// JSON-encoded arguments string.
        arguments_json: String,
    },
    /// `response.done`.
    ResponseDone {
        /// Completed response identifier.
        response_id: String,
        /// Response status (`"completed"`, `"cancelled"`, `"failed"`, etc.).
        status: String,
    },
    /// `error` event from the server.
    Error {
        /// Machine-readable error code.
        code: String,
        /// Human-readable error message.
        message: String,
    },
    /// Any other unrecognized server event type.
    Other {
        /// Event `"type"` string.
        event_type: String,
    },
}

/// Pure sans-I/O OpenAI Realtime API protocol adapter (24 kHz PCM16).
#[derive(Debug, Clone, Default)]
pub struct OpenAiRealtimeAdapter;

impl OpenAiRealtimeAdapter {
    /// OpenAI Realtime PCM16 sample rate in Hz (`24_000`).
    pub const SAMPLE_RATE: u32 = 24_000;

    /// Formats a `session.update` client event JSON message.
    #[must_use]
    pub fn session_update(config: &OpenAiSessionConfig) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("{\"type\":\"session.update\",\"session\":{\"modalities\":[");
        for (i, m) in config.modalities.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json_str(m, &mut out);
        }
        out.push_str("],\"voice\":");
        write_json_str(&config.voice, &mut out);
        out.push_str(",\"input_audio_format\":");
        write_json_str(&config.input_audio_format, &mut out);
        out.push_str(",\"output_audio_format\":");
        write_json_str(&config.output_audio_format, &mut out);
        if let Some(ref instr) = config.instructions {
            out.push_str(",\"instructions\":");
            write_json_str(instr, &mut out);
        }
        if config.server_vad {
            out.push_str(",\"turn_detection\":{\"type\":\"server_vad\"}");
        } else {
            out.push_str(",\"turn_detection\":null");
        }
        out.push_str("}}");
        out
    }

    /// Encodes 24 kHz mono PCM16 samples into an `input_audio_buffer.append` JSON frame.
    #[must_use]
    pub fn input_audio_buffer_append(pcm_24khz: &[i16]) -> String {
        let b64 = encode_pcm16_base64(pcm_24khz);
        let mut out = String::with_capacity(48 + b64.len());
        out.push_str("{\"type\":\"input_audio_buffer.append\",\"audio\":\"");
        out.push_str(&b64);
        out.push_str("\"}");
        out
    }

    /// Formats an `input_audio_buffer.commit` client event.
    #[must_use]
    pub fn input_audio_buffer_commit() -> String {
        "{\"type\":\"input_audio_buffer.commit\"}".to_owned()
    }

    /// Formats an `input_audio_buffer.clear` client event (sent on barge-in).
    #[must_use]
    pub fn input_audio_buffer_clear() -> String {
        "{\"type\":\"input_audio_buffer.clear\"}".to_owned()
    }

    /// Formats a `response.create` client event.
    #[must_use]
    pub fn response_create() -> String {
        "{\"type\":\"response.create\"}".to_owned()
    }

    /// Formats a `response.cancel` client event (sent on barge-in to halt TTS generation).
    #[must_use]
    pub fn response_cancel() -> String {
        "{\"type\":\"response.cancel\"}".to_owned()
    }

    /// Returns the canonical two-message barge-in sequence (`response.cancel` followed by
    /// `input_audio_buffer.clear`).
    #[must_use]
    pub fn barge_in_messages() -> [String; 2] {
        [Self::response_cancel(), Self::input_audio_buffer_clear()]
    }

    /// Formats a `conversation.item.create` function-call output message.
    #[must_use]
    pub fn function_call_output(call_id: &str, output_json: &str) -> String {
        let mut out = String::with_capacity(128 + output_json.len());
        out.push_str(
            "{\"type\":\"conversation.item.create\",\"item\":{\"type\":\"function_call_output\",\"call_id\":",
        );
        write_json_str(call_id, &mut out);
        out.push_str(",\"output\":");
        write_json_str(output_json, &mut out);
        out.push_str("}}");
        out
    }

    /// Parses an inbound JSON server event from OpenAI Realtime.
    pub fn parse_server_event(json: &str) -> Result<OpenAiServerEvent, AdapterError> {
        let root = parse_json_object(json)?;
        let event_type = get_str(&root, "type").ok_or(AdapterError::MissingField("type"))?;

        match event_type {
            "session.created" | "session.updated" => {
                let session_id = get_obj(&root, "session")
                    .and_then(|s| get_str(s, "id"))
                    .unwrap_or("")
                    .to_owned();
                Ok(OpenAiServerEvent::SessionUpdated { session_id })
            }
            "input_audio_buffer.speech_started" => {
                Ok(OpenAiServerEvent::InputAudioBufferSpeechStarted {
                    audio_start_ms: get_u64(&root, "audio_start_ms").unwrap_or(0),
                    item_id: get_str(&root, "item_id").unwrap_or("").to_owned(),
                })
            }
            "input_audio_buffer.speech_stopped" => {
                Ok(OpenAiServerEvent::InputAudioBufferSpeechStopped {
                    audio_end_ms: get_u64(&root, "audio_end_ms").unwrap_or(0),
                    item_id: get_str(&root, "item_id").unwrap_or("").to_owned(),
                })
            }
            "response.audio.delta" | "response.output_audio.delta" => {
                let delta_b64 =
                    get_str(&root, "delta").ok_or(AdapterError::MissingField("delta"))?;
                let pcm_24khz = decode_pcm16_base64(delta_b64)?;
                Ok(OpenAiServerEvent::ResponseAudioDelta {
                    response_id: get_str(&root, "response_id").unwrap_or("").to_owned(),
                    item_id: get_str(&root, "item_id").unwrap_or("").to_owned(),
                    pcm_24khz,
                })
            }
            "response.audio_transcript.delta" | "response.output_audio_transcript.delta" => {
                let delta = get_str(&root, "delta")
                    .ok_or(AdapterError::MissingField("delta"))?
                    .to_owned();
                Ok(OpenAiServerEvent::ResponseAudioTranscriptDelta {
                    response_id: get_str(&root, "response_id").unwrap_or("").to_owned(),
                    item_id: get_str(&root, "item_id").unwrap_or("").to_owned(),
                    delta,
                })
            }
            "response.function_call_arguments.done" => {
                Ok(OpenAiServerEvent::ResponseFunctionCallArgumentsDone {
                    call_id: get_str(&root, "call_id")
                        .ok_or(AdapterError::MissingField("call_id"))?
                        .to_owned(),
                    name: get_str(&root, "name").unwrap_or("").to_owned(),
                    arguments_json: get_str(&root, "arguments")
                        .ok_or(AdapterError::MissingField("arguments"))?
                        .to_owned(),
                })
            }
            "response.done" => {
                let resp = get_obj(&root, "response");
                let response_id = resp
                    .and_then(|r| get_str(r, "id"))
                    .or_else(|| get_str(&root, "response_id"))
                    .unwrap_or("")
                    .to_owned();
                let status = resp
                    .and_then(|r| get_str(r, "status"))
                    .unwrap_or("completed")
                    .to_owned();
                Ok(OpenAiServerEvent::ResponseDone {
                    response_id,
                    status,
                })
            }
            "error" => {
                let err = get_obj(&root, "error");
                Ok(OpenAiServerEvent::Error {
                    code: err
                        .and_then(|e| get_str(e, "code"))
                        .unwrap_or("")
                        .to_owned(),
                    message: err
                        .and_then(|e| get_str(e, "message"))
                        .unwrap_or("")
                        .to_owned(),
                })
            }
            other => Ok(OpenAiServerEvent::Other {
                event_type: other.to_owned(),
            }),
        }
    }
}

// ===========================================================================
// 2. Gemini Multimodal Live API Adapter (16 kHz input / 24 kHz output + vision)
// ===========================================================================

/// Setup configuration sent as the first frame to the Gemini Multimodal Live WebSocket API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiLiveSetupConfig {
    /// Model resource name (e.g. `"models/gemini-2.5-flash-native-audio-preview"`).
    pub model: String,
    /// Desired response modalities (default `["AUDIO"]`).
    pub response_modalities: Vec<String>,
    /// Optional prebuilt voice name (e.g. `"Puck"`, `"Aoede"`).
    pub voice_name: Option<String>,
    /// Optional system instruction text.
    pub system_instruction: Option<String>,
}

impl Default for GeminiLiveSetupConfig {
    fn default() -> Self {
        Self {
            model: "models/gemini-2.5-flash-native-audio-preview".to_owned(),
            response_modalities: vec!["AUDIO".to_owned()],
            voice_name: None,
            system_instruction: None,
        }
    }
}

/// Decoded audio chunk returned inside a Gemini Live `serverContent.modelTurn`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiAudioChunk {
    /// MIME type reported by Gemini (e.g. `"audio/pcm;rate=24000"`).
    pub mime_type: String,
    /// Decoded little-endian PCM16 samples.
    pub pcm: Vec<i16>,
}

/// Tool/function invocation returned inside a Gemini Live `toolCall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiToolCall {
    /// Unique tool call identifier.
    pub id: String,
    /// Function name.
    pub name: String,
    /// JSON-serialized arguments object.
    pub args_json: String,
}

/// Parsed inbound server event from the Gemini Multimodal Live API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GeminiServerEvent {
    /// `setupComplete` handshake acknowledgement.
    SetupComplete,
    /// `serverContent.modelTurn` with decoded audio chunks and/or text parts.
    ModelTurn {
        /// Decoded PCM16 audio chunks.
        audio_chunks: Vec<GeminiAudioChunk>,
        /// Incremental text parts.
        text_parts: Vec<String>,
        /// Whether `serverContent.turnComplete` was simultaneously `true`.
        turn_complete: bool,
    },
    /// `serverContent.interrupted == true`: model playback was interrupted by user barge-in.
    Interrupted,
    /// `serverContent.turnComplete == true` without new content parts.
    TurnComplete,
    /// `toolCall.functionCalls`: one or more function calls requested by the model.
    ToolCall {
        /// Requested function invocations.
        calls: Vec<GeminiToolCall>,
    },
    /// `toolCallCancellation.ids`: cancelled pending tool calls (e.g. after barge-in).
    ToolCallCancellation {
        /// Cancelled call IDs.
        ids: Vec<String>,
    },
    /// Any other unrecognized server message.
    Other,
}

/// Pure sans-I/O Google Gemini Multimodal Live API protocol adapter.
#[derive(Debug, Clone, Default)]
pub struct GeminiLiveAdapter;

impl GeminiLiveAdapter {
    /// Gemini Live inbound PCM16 audio sample rate in Hz (`16_000`).
    pub const INPUT_SAMPLE_RATE: u32 = 16_000;
    /// Gemini Live outbound PCM16 audio sample rate in Hz (`24_000`).
    pub const OUTPUT_SAMPLE_RATE: u32 = 24_000;

    /// Builds the initial `setup` JSON message.
    #[must_use]
    pub fn setup(config: &GeminiLiveSetupConfig) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("{\"setup\":{\"model\":");
        write_json_str(&config.model, &mut out);
        out.push_str(",\"generationConfig\":{\"responseModalities\":[");
        for (i, m) in config.response_modalities.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_json_str(m, &mut out);
        }
        out.push(']');
        if let Some(ref voice) = config.voice_name {
            out.push_str(
                ",\"speechConfig\":{\"voiceConfig\":{\"prebuiltVoiceConfig\":{\"voiceName\":",
            );
            write_json_str(voice, &mut out);
            out.push_str("}}}");
        }
        out.push('}');
        if let Some(ref sys) = config.system_instruction {
            out.push_str(",\"systemInstruction\":{\"parts\":[{\"text\":");
            write_json_str(sys, &mut out);
            out.push_str("}]}");
        }
        out.push_str("}}");
        out
    }

    /// Encodes 16 kHz mono PCM16 audio into a `realtimeInput` JSON chunk.
    #[must_use]
    pub fn realtime_input_audio(pcm_16khz: &[i16]) -> String {
        let b64 = encode_pcm16_base64(pcm_16khz);
        let mut out = String::with_capacity(96 + b64.len());
        out.push_str("{\"realtimeInput\":{\"mediaChunks\":[{\"mimeType\":\"audio/pcm;rate=16000\",\"data\":\"");
        out.push_str(&b64);
        out.push_str("\"}]}}");
        out
    }

    /// Encodes an image/video vision frame (e.g. `"image/jpeg"`) into a `realtimeInput` JSON chunk.
    #[must_use]
    pub fn realtime_input_vision(mime_type: &str, frame_bytes: &[u8]) -> String {
        let b64 = base64_encode(frame_bytes);
        let mut out = String::with_capacity(80 + mime_type.len() + b64.len());
        out.push_str("{\"realtimeInput\":{\"mediaChunks\":[{\"mimeType\":");
        write_json_str(mime_type, &mut out);
        out.push_str(",\"data\":\"");
        out.push_str(&b64);
        out.push_str("\"}]}}");
        out
    }

    /// Formats a `clientContent` turn (e.g. text prompt or contextual message).
    #[must_use]
    pub fn client_content_text(role: &str, text: &str, turn_complete: bool) -> String {
        let mut out = String::with_capacity(96 + text.len());
        out.push_str("{\"clientContent\":{\"turns\":[{\"role\":");
        write_json_str(role, &mut out);
        out.push_str(",\"parts\":[{\"text\":");
        write_json_str(text, &mut out);
        out.push_str("}]}],\"turnComplete\":");
        out.push_str(if turn_complete { "true" } else { "false" });
        out.push_str("}}");
        out
    }

    /// Formats a `toolResponse` carrying a JSON function response for `call_id`.
    #[must_use]
    pub fn tool_response(call_id: &str, name: &str, response_json: &str) -> String {
        let mut out = String::with_capacity(128 + response_json.len());
        out.push_str("{\"toolResponse\":{\"functionResponses\":[{\"id\":");
        write_json_str(call_id, &mut out);
        out.push_str(",\"name\":");
        write_json_str(name, &mut out);
        out.push_str(",\"response\":");
        // Embed valid JSON object directly; otherwise wrap in {"result": "..."}.
        let trimmed = response_json.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            out.push_str(trimmed);
        } else {
            out.push_str("{\"result\":");
            write_json_str(response_json, &mut out);
            out.push('}');
        }
        out.push_str("}]}}");
        out
    }

    /// Parses an inbound JSON server message from Gemini Multimodal Live.
    pub fn parse_server_event(json: &str) -> Result<GeminiServerEvent, AdapterError> {
        let root = parse_json_object(json)?;

        if find_field(&root, "setupComplete").is_some() {
            return Ok(GeminiServerEvent::SetupComplete);
        }

        if let Some(cancel) = get_obj(&root, "toolCallCancellation") {
            let ids = get_array(cancel, "ids")
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| match v {
                            JsonValue::String(s) => Some(s.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Ok(GeminiServerEvent::ToolCallCancellation { ids });
        }

        if let Some(tc) = get_obj(&root, "toolCall") {
            let mut calls = Vec::new();
            if let Some(arr) = get_array(tc, "functionCalls") {
                for item in arr {
                    if let JsonValue::Object(obj) = item {
                        let id = get_str(obj, "id").unwrap_or("").to_owned();
                        let name = get_str(obj, "name").unwrap_or("").to_owned();
                        let args_json = find_field(obj, "args")
                            .map(json_value_to_string)
                            .unwrap_or_else(|| "{}".to_owned());
                        calls.push(GeminiToolCall {
                            id,
                            name,
                            args_json,
                        });
                    }
                }
            }
            return Ok(GeminiServerEvent::ToolCall { calls });
        }

        if let Some(sc) = get_obj(&root, "serverContent") {
            if get_bool(sc, "interrupted") == Some(true) {
                return Ok(GeminiServerEvent::Interrupted);
            }
            let turn_complete = get_bool(sc, "turnComplete").unwrap_or(false);
            if let Some(model_turn) = get_obj(sc, "modelTurn") {
                let mut audio_chunks = Vec::new();
                let mut text_parts = Vec::new();
                if let Some(parts) = get_array(model_turn, "parts") {
                    for part in parts {
                        if let JsonValue::Object(obj) = part {
                            if let Some(text) = get_str(obj, "text") {
                                text_parts.push(text.to_owned());
                            }
                            if let Some(inline) = get_obj(obj, "inlineData") {
                                let mime_type =
                                    get_str(inline, "mimeType").unwrap_or("").to_owned();
                                if let Some(b64) = get_str(inline, "data") {
                                    let pcm = decode_pcm16_base64(b64)?;
                                    audio_chunks.push(GeminiAudioChunk { mime_type, pcm });
                                }
                            }
                        }
                    }
                }
                return Ok(GeminiServerEvent::ModelTurn {
                    audio_chunks,
                    text_parts,
                    turn_complete,
                });
            }
            if turn_complete {
                return Ok(GeminiServerEvent::TurnComplete);
            }
        }

        Ok(GeminiServerEvent::Other)
    }
}

// ===========================================================================
// 3. Deepgram Nova / Flux Streaming STT Adapter
// ===========================================================================

/// Query configuration for Deepgram streaming STT WebSocket sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeepgramConfig {
    /// Model identifier (e.g. `"nova-3"`, `"flux-general-en"`).
    pub model: String,
    /// Input PCM sample rate in Hz (default `16_000`).
    pub sample_rate: u32,
    /// Channel count (default `1`).
    pub channels: u16,
    /// Emit interim hypotheses before finalization.
    pub interim_results: bool,
    /// Endpointing silence threshold in milliseconds (e.g. `300`).
    pub endpointing_ms: u32,
    /// Emit `UtteranceEnd` events after `utterance_end_ms` silence, if set.
    pub utterance_end_ms: Option<u32>,
}

impl Default for DeepgramConfig {
    fn default() -> Self {
        Self {
            model: "nova-3".to_owned(),
            sample_rate: 16_000,
            channels: 1,
            interim_results: true,
            endpointing_ms: 300,
            utterance_end_ms: Some(1_000),
        }
    }
}

/// Parsed inbound JSON event from Deepgram streaming STT.
#[derive(Debug, Clone, PartialEq)]
pub enum DeepgramEvent {
    /// Transcription `Results` message.
    Results {
        /// Top alternative transcript text.
        transcript: String,
        /// Top alternative confidence in `0.0..=1.0`.
        confidence: f64,
        /// Segment is finalized.
        is_final: bool,
        /// Endpointing detected end-of-speech.
        speech_final: bool,
        /// Segment start offset in seconds.
        start_secs: f64,
        /// Segment duration in seconds.
        duration_secs: f64,
    },
    /// `SpeechStarted` VAD onset event.
    SpeechStarted {
        /// Stream timestamp in seconds.
        timestamp_secs: f64,
    },
    /// `UtteranceEnd` event.
    UtteranceEnd {
        /// Timestamp of the last word end in seconds.
        last_word_end_secs: f64,
    },
    /// `Metadata` session envelope.
    Metadata {
        /// Deepgram request UUID.
        request_id: String,
    },
    /// Any other event type.
    Other {
        /// Event `"type"` string.
        event_type: String,
    },
}

/// Pure sans-I/O Deepgram Nova / Flux streaming STT protocol adapter.
#[derive(Debug, Clone, Default)]
pub struct DeepgramAdapter;

impl DeepgramAdapter {
    /// Builds the Deepgram WebSocket query string for `config`.
    #[must_use]
    pub fn query_params(config: &DeepgramConfig) -> String {
        let mut q = format!(
            "model={}&encoding=linear16&sample_rate={}&channels={}&interim_results={}&endpointing={}",
            config.model,
            config.sample_rate,
            config.channels,
            config.interim_results,
            config.endpointing_ms
        );
        if let Some(ue) = config.utterance_end_ms {
            q.push_str(&format!("&utterance_end_ms={ue}"));
        }
        q
    }

    /// Encodes mono PCM16 samples into a raw little-endian binary WebSocket frame.
    #[must_use]
    pub fn encode_audio_frame(pcm: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(pcm.len() * 2);
        for &s in pcm {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    /// Formats a `KeepAlive` JSON control frame.
    #[must_use]
    pub fn keep_alive() -> String {
        "{\"type\":\"KeepAlive\"}".to_owned()
    }

    /// Formats a `Finalize` JSON control frame to flush pending transcripts immediately.
    #[must_use]
    pub fn finalize() -> String {
        "{\"type\":\"Finalize\"}".to_owned()
    }

    /// Formats a `CloseStream` JSON control frame.
    #[must_use]
    pub fn close_stream() -> String {
        "{\"type\":\"CloseStream\"}".to_owned()
    }

    /// Parses an inbound JSON event from Deepgram.
    pub fn parse_event(json: &str) -> Result<DeepgramEvent, AdapterError> {
        let root = parse_json_object(json)?;
        let event_type = get_str(&root, "type").ok_or(AdapterError::MissingField("type"))?;
        match event_type {
            "Results" => {
                let alt = get_obj(&root, "channel")
                    .and_then(|c| get_array(c, "alternatives"))
                    .and_then(|arr| arr.first())
                    .and_then(|v| match v {
                        JsonValue::Object(o) => Some(o.as_slice()),
                        _ => None,
                    });
                let transcript = alt
                    .and_then(|a| get_str(a, "transcript"))
                    .unwrap_or("")
                    .to_owned();
                let confidence = alt.and_then(|a| get_f64(a, "confidence")).unwrap_or(0.0);
                Ok(DeepgramEvent::Results {
                    transcript,
                    confidence,
                    is_final: get_bool(&root, "is_final").unwrap_or(false),
                    speech_final: get_bool(&root, "speech_final").unwrap_or(false),
                    start_secs: get_f64(&root, "start").unwrap_or(0.0),
                    duration_secs: get_f64(&root, "duration").unwrap_or(0.0),
                })
            }
            "SpeechStarted" => {
                let timestamp_secs = get_array(&root, "timestamp")
                    .and_then(|arr| arr.first())
                    .and_then(json_as_f64)
                    .or_else(|| get_f64(&root, "timestamp"))
                    .unwrap_or(0.0);
                Ok(DeepgramEvent::SpeechStarted { timestamp_secs })
            }
            "UtteranceEnd" => Ok(DeepgramEvent::UtteranceEnd {
                last_word_end_secs: get_f64(&root, "last_word_end").unwrap_or(0.0),
            }),
            "Metadata" => Ok(DeepgramEvent::Metadata {
                request_id: get_str(&root, "request_id").unwrap_or("").to_owned(),
            }),
            other => Ok(DeepgramEvent::Other {
                event_type: other.to_owned(),
            }),
        }
    }
}

// ===========================================================================
// 4. ElevenLabs Streaming WebSocket TTS Adapter
// ===========================================================================

/// Beginning-of-stream configuration for ElevenLabs WebSocket TTS.
#[derive(Debug, Clone, PartialEq)]
pub struct ElevenLabsConfig {
    /// Voice stability (`0.0..=1.0`, default `0.5`).
    pub stability: f32,
    /// Voice similarity boost (`0.0..=1.0`, default `0.75`).
    pub similarity_boost: f32,
    /// Output PCM format query token (e.g. `"pcm_24000"` or `"pcm_16000"`).
    pub output_format: String,
    /// Optional model identifier (e.g. `"eleven_flash_v2_5"`).
    pub model_id: String,
}

impl Default for ElevenLabsConfig {
    fn default() -> Self {
        Self {
            stability: 0.5,
            similarity_boost: 0.75,
            output_format: "pcm_24000".to_owned(),
            model_id: "eleven_flash_v2_5".to_owned(),
        }
    }
}

/// Parsed inbound JSON event from ElevenLabs streaming WebSocket TTS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevenLabsEvent {
    /// Synthesized PCM16 audio chunk.
    AudioChunk {
        /// Decoded little-endian PCM16 audio samples.
        pcm: Vec<i16>,
        /// `true` if `isFinal` was set on this same frame.
        is_final: bool,
    },
    /// Stream completion marker (`isFinal: true` with no audio payload).
    Final,
    /// Unrecognized or empty keep-alive frame.
    Other,
}

/// Pure sans-I/O ElevenLabs streaming WebSocket TTS protocol adapter.
#[derive(Debug, Clone, Default)]
pub struct ElevenLabsAdapter;

impl ElevenLabsAdapter {
    /// Builds the WebSocket query parameters (`model_id` and `output_format`).
    #[must_use]
    pub fn query_params(config: &ElevenLabsConfig) -> String {
        format!(
            "model_id={}&output_format={}",
            config.model_id, config.output_format
        )
    }

    /// Builds the beginning-of-stream (BOS) JSON initialization message.
    #[must_use]
    pub fn bos_message(config: &ElevenLabsConfig) -> String {
        format!(
            "{{\"text\":\" \",\"voice_settings\":{{\"stability\":{:.3},\"similarity_boost\":{:.3}}}}}",
            config.stability.clamp(0.0, 1.0),
            config.similarity_boost.clamp(0.0, 1.0)
        )
    }

    /// Builds an incremental text chunk message for low-latency streaming synthesis.
    #[must_use]
    pub fn text_chunk(text: &str, try_trigger_generation: bool, flush: bool) -> String {
        let mut out = String::with_capacity(64 + text.len());
        out.push_str("{\"text\":");
        write_json_str(text, &mut out);
        out.push_str(",\"try_trigger_generation\":");
        out.push_str(if try_trigger_generation {
            "true"
        } else {
            "false"
        });
        if flush {
            out.push_str(",\"flush\":true");
        }
        out.push('}');
        out
    }

    /// Builds the end-of-stream (EOS) empty-text flush message.
    #[must_use]
    pub fn eos_message() -> String {
        "{\"text\":\"\"}".to_owned()
    }

    /// Parses an inbound JSON frame from ElevenLabs WebSocket TTS (for PCM16 output formats).
    pub fn parse_event(json: &str) -> Result<ElevenLabsEvent, AdapterError> {
        let root = parse_json_object(json)?;
        let is_final = get_bool(&root, "isFinal").unwrap_or(false);
        if let Some(audio_b64) = get_str(&root, "audio")
            && !audio_b64.is_empty()
        {
            let pcm = decode_pcm16_base64(audio_b64)?;
            return Ok(ElevenLabsEvent::AudioChunk { pcm, is_final });
        }
        if is_final {
            return Ok(ElevenLabsEvent::Final);
        }
        Ok(ElevenLabsEvent::Other)
    }
}

// ===========================================================================
// Pure-Rust Base64 + PCM16 helpers and Minimal RFC 8259 JSON parser
// ===========================================================================

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const MAX_JSON_DEPTH: usize = 32;

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let raw = input.as_bytes();
    if raw.is_empty() {
        return Some(Vec::new());
    }
    let stripped = match raw.iter().position(|&b| b == b'=') {
        Some(pad_pos) => {
            if !raw.len().is_multiple_of(4) {
                return None;
            }
            let pad_len = raw.len() - pad_pos;
            if pad_len > 2 || !raw[pad_pos..].iter().all(|&b| b == b'=') {
                return None;
            }
            &raw[..pad_pos]
        }
        None => raw,
    };
    if stripped.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((stripped.len() * 3) / 4);
    let (chunks, rem) = stripped.as_chunks::<4>();
    for c in chunks {
        let v0 = b64_val(c[0])?;
        let v1 = b64_val(c[1])?;
        let v2 = b64_val(c[2])?;
        let v3 = b64_val(c[3])?;
        let triple =
            (u32::from(v0) << 18) | (u32::from(v1) << 12) | (u32::from(v2) << 6) | u32::from(v3);
        out.push(((triple >> 16) & 0xFF) as u8);
        out.push(((triple >> 8) & 0xFF) as u8);
        out.push((triple & 0xFF) as u8);
    }
    match rem {
        [] => {}
        [c0, c1] => {
            let v0 = b64_val(*c0)?;
            let v1 = b64_val(*c1)?;
            out.push((v0 << 2) | (v1 >> 4));
        }
        [c0, c1, c2] => {
            let v0 = b64_val(*c0)?;
            let v1 = b64_val(*c1)?;
            let v2 = b64_val(*c2)?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        }
        _ => return None,
    }
    Some(out)
}

#[inline]
const fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn encode_pcm16_base64(pcm: &[i16]) -> String {
    let mut bytes = Vec::with_capacity(pcm.len() * 2);
    for &s in pcm {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    base64_encode(&bytes)
}

fn decode_pcm16_base64(b64: &str) -> Result<Vec<i16>, AdapterError> {
    let bytes = base64_decode(b64).ok_or(AdapterError::InvalidBase64Audio)?;
    if !bytes.len().is_multiple_of(2) {
        return Err(AdapterError::InvalidBase64Audio);
    }
    let mut pcm = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        pcm.push(i16::from_le_bytes([pair[0], pair[1]]));
    }
    Ok(pcm)
}

fn write_json_str(value: &str, out: &mut String) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let hex = b"0123456789abcdef";
                let code = c as usize;
                out.push_str("\\u00");
                out.push(hex[(code >> 4) & 0xF] as char);
                out.push(hex[code & 0xF] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Debug, Clone)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

fn json_value_to_string(v: &JsonValue) -> String {
    let mut out = String::new();
    write_json_value(v, &mut out);
    out
}

fn write_json_value(v: &JsonValue, out: &mut String) {
    match v {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Number(raw) => out.push_str(raw),
        JsonValue::String(s) => write_json_str(s, out),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_value(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(entries) => {
            out.push('{');
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_str(k, out);
                out.push(':');
                write_json_value(val, out);
            }
            out.push('}');
        }
    }
}

fn parse_json_object(input: &str) -> Result<Vec<(String, JsonValue)>, AdapterError> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos < parser.bytes.len() {
        return Err(AdapterError::MalformedJson {
            position: parser.pos,
            reason: "trailing characters",
        });
    }
    match val {
        JsonValue::Object(entries) => Ok(entries),
        _ => Err(AdapterError::MalformedJson {
            position: 0,
            reason: "expected JSON object",
        }),
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn err(&self, reason: &'static str) -> AdapterError {
        AdapterError::MalformedJson {
            position: self.pos,
            reason,
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, AdapterError> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.err("max JSON depth exceeded"));
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.parse_lit(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_lit(b"false", JsonValue::Bool(false)),
            Some(b'n') => self.parse_lit(b"null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => Err(self.err("unexpected token")),
            None => Err(self.err("unexpected end of input")),
        }
    }

    fn parse_lit(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, AdapterError> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(self.err("invalid literal"))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, AdapterError> {
        self.pos += 1;
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected object key string"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':'"));
            }
            self.pos += 1;
            let value = self.parse_value(depth + 1)?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => return Err(self.err("expected ',' or '}'")),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, AdapterError> {
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, AdapterError> {
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(self.err("unpaired high surrogate"));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(self.err("invalid low surrogate"));
                                }
                                let scalar = 0x10000
                                    + ((u32::from(code) - 0xD800) << 10)
                                    + (u32::from(low) - 0xDC00);
                                let ch = char::from_u32(scalar)
                                    .ok_or_else(|| self.err("invalid scalar"))?;
                                out.push(ch);
                            } else {
                                let ch = char::from_u32(u32::from(code))
                                    .ok_or_else(|| self.err("invalid scalar"))?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(self.err("invalid escape")),
                    }
                }
                0x00..=0x1F => return Err(self.err("unescaped control character")),
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| self.err("invalid utf-8"))?;
                    let ch = rest.chars().next().ok_or_else(|| self.err("eof"))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(self.err("unterminated string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, AdapterError> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| self.err("truncated \\uXXXX"))?;
        let mut val = 0u16;
        for &b in slice {
            let d = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => return Err(self.err("invalid hex digit")),
            };
            val = (val << 4) | d;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue, AdapterError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("expected digit after '.'"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("expected digit in exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| self.err("invalid number utf-8"))?
            .to_owned();
        Ok(JsonValue::Number(raw))
    }
}

fn find_field<'a>(entries: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
    entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn get_str<'a>(entries: &'a [(String, JsonValue)], key: &str) -> Option<&'a str> {
    match find_field(entries, key) {
        Some(JsonValue::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn get_bool(entries: &[(String, JsonValue)], key: &str) -> Option<bool> {
    match find_field(entries, key) {
        Some(JsonValue::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn get_u64(entries: &[(String, JsonValue)], key: &str) -> Option<u64> {
    match find_field(entries, key) {
        Some(JsonValue::Number(n)) => n.parse::<u64>().ok(),
        _ => None,
    }
}

fn get_f64(entries: &[(String, JsonValue)], key: &str) -> Option<f64> {
    find_field(entries, key).and_then(json_as_f64)
}

fn json_as_f64(v: &JsonValue) -> Option<f64> {
    match v {
        JsonValue::Number(n) => n.parse::<f64>().ok(),
        _ => None,
    }
}

fn get_obj<'a>(entries: &'a [(String, JsonValue)], key: &str) -> Option<&'a [(String, JsonValue)]> {
    match find_field(entries, key) {
        Some(JsonValue::Object(o)) => Some(o.as_slice()),
        _ => None,
    }
}

fn get_array<'a>(entries: &'a [(String, JsonValue)], key: &str) -> Option<&'a [JsonValue]> {
    match find_field(entries, key) {
        Some(JsonValue::Array(a)) => Some(a.as_slice()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_realtime_roundtrip_and_barge_in() {
        let cfg = OpenAiSessionConfig {
            voice: "verse".to_owned(),
            instructions: Some("You are a concise voice agent.".to_owned()),
            ..OpenAiSessionConfig::default()
        };
        let update = OpenAiRealtimeAdapter::session_update(&cfg);
        assert!(update.contains("\"type\":\"session.update\""));
        assert!(update.contains("\"voice\":\"verse\""));
        assert!(update.contains("\"input_audio_format\":\"pcm16\""));

        let pcm = vec![0i16, 1234, -5678, 32_767, -32_768];
        let append = OpenAiRealtimeAdapter::input_audio_buffer_append(&pcm);
        let parsed_append = parse_json_object(&append).unwrap();
        let b64 = get_str(&parsed_append, "audio").unwrap();
        assert_eq!(decode_pcm16_base64(b64).unwrap(), pcm);

        // Barge-in sequence.
        let [cancel, clear] = OpenAiRealtimeAdapter::barge_in_messages();
        assert_eq!(cancel, "{\"type\":\"response.cancel\"}");
        assert_eq!(clear, "{\"type\":\"input_audio_buffer.clear\"}");

        // Parse inbound audio delta.
        let server_audio = format!(
            "{{\"type\":\"response.audio.delta\",\"response_id\":\"resp_1\",\"item_id\":\"item_1\",\"delta\":\"{b64}\"}}"
        );
        assert_eq!(
            OpenAiRealtimeAdapter::parse_server_event(&server_audio).unwrap(),
            OpenAiServerEvent::ResponseAudioDelta {
                response_id: "resp_1".to_owned(),
                item_id: "item_1".to_owned(),
                pcm_24khz: pcm,
            }
        );

        // Parse transcript delta, speech started, and function call done.
        let tr = "{\"type\":\"response.audio_transcript.delta\",\"response_id\":\"r1\",\"item_id\":\"i1\",\"delta\":\"Hello!\"}";
        assert_eq!(
            OpenAiRealtimeAdapter::parse_server_event(tr).unwrap(),
            OpenAiServerEvent::ResponseAudioTranscriptDelta {
                response_id: "r1".to_owned(),
                item_id: "i1".to_owned(),
                delta: "Hello!".to_owned(),
            }
        );

        let started = "{\"type\":\"input_audio_buffer.speech_started\",\"audio_start_ms\":1420,\"item_id\":\"u1\"}";
        assert_eq!(
            OpenAiRealtimeAdapter::parse_server_event(started).unwrap(),
            OpenAiServerEvent::InputAudioBufferSpeechStarted {
                audio_start_ms: 1420,
                item_id: "u1".to_owned(),
            }
        );

        let fn_done = "{\"type\":\"response.function_call_arguments.done\",\"call_id\":\"c1\",\"name\":\"book_flight\",\"arguments\":\"{\\\"to\\\":\\\"SFO\\\"}\"}";
        assert_eq!(
            OpenAiRealtimeAdapter::parse_server_event(fn_done).unwrap(),
            OpenAiServerEvent::ResponseFunctionCallArgumentsDone {
                call_id: "c1".to_owned(),
                name: "book_flight".to_owned(),
                arguments_json: "{\"to\":\"SFO\"}".to_owned(),
            }
        );

        let fn_out = OpenAiRealtimeAdapter::function_call_output("c1", "{\"ok\":true}");
        assert!(fn_out.contains("\"function_call_output\""));
    }

    #[test]
    fn gemini_live_audio_vision_tools_and_interrupted() {
        let setup = GeminiLiveAdapter::setup(&GeminiLiveSetupConfig {
            voice_name: Some("Puck".to_owned()),
            system_instruction: Some("See and speak clearly.".to_owned()),
            ..GeminiLiveSetupConfig::default()
        });
        assert!(setup.contains("\"setup\""));
        assert!(setup.contains("\"Puck\""));

        let pcm = vec![100i16, -200, 300, -400];
        let audio_msg = GeminiLiveAdapter::realtime_input_audio(&pcm);
        assert!(audio_msg.contains("audio/pcm;rate=16000"));

        let jpeg_stub = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let vision_msg = GeminiLiveAdapter::realtime_input_vision("image/jpeg", &jpeg_stub);
        assert!(vision_msg.contains("\"image/jpeg\""));
        assert!(vision_msg.contains(&base64_encode(&jpeg_stub)));

        let tool_resp = GeminiLiveAdapter::tool_response("tc-9", "lookup", "{\"price\":42}");
        assert!(tool_resp.contains("\"toolResponse\""));
        assert!(tool_resp.contains("\"price\":42"));

        // Parse inbound modelTurn with audio + text.
        let b64 = encode_pcm16_base64(&pcm);
        let model_turn = format!(
            "{{\"serverContent\":{{\"modelTurn\":{{\"parts\":[{{\"text\":\"Hi\"}},{{\"inlineData\":{{\"mimeType\":\"audio/pcm;rate=24000\",\"data\":\"{b64}\"}}}}]}},\"turnComplete\":false}}}}"
        );
        assert_eq!(
            GeminiLiveAdapter::parse_server_event(&model_turn).unwrap(),
            GeminiServerEvent::ModelTurn {
                audio_chunks: vec![GeminiAudioChunk {
                    mime_type: "audio/pcm;rate=24000".to_owned(),
                    pcm,
                }],
                text_parts: vec!["Hi".to_owned()],
                turn_complete: false,
            }
        );

        // Parse barge-in `interrupted`.
        assert_eq!(
            GeminiLiveAdapter::parse_server_event("{\"serverContent\":{\"interrupted\":true}}")
                .unwrap(),
            GeminiServerEvent::Interrupted
        );

        // Parse `toolCall`.
        let tc = "{\"toolCall\":{\"functionCalls\":[{\"id\":\"f1\",\"name\":\"get_time\",\"args\":{\"tz\":\"UTC\"}}]}}";
        assert_eq!(
            GeminiLiveAdapter::parse_server_event(tc).unwrap(),
            GeminiServerEvent::ToolCall {
                calls: vec![GeminiToolCall {
                    id: "f1".to_owned(),
                    name: "get_time".to_owned(),
                    args_json: "{\"tz\":\"UTC\"}".to_owned(),
                }]
            }
        );
    }

    #[test]
    fn deepgram_and_elevenlabs_adapters_roundtrip() {
        let dg_query = DeepgramAdapter::query_params(&DeepgramConfig::default());
        assert!(dg_query.contains("model=nova-3"));
        assert!(dg_query.contains("sample_rate=16000"));
        assert_eq!(
            DeepgramAdapter::encode_audio_frame(&[0x0102, -1]),
            vec![0x02, 0x01, 0xFF, 0xFF]
        );
        assert_eq!(DeepgramAdapter::keep_alive(), "{\"type\":\"KeepAlive\"}");
        assert_eq!(DeepgramAdapter::finalize(), "{\"type\":\"Finalize\"}");

        let dg_res = r#"{"type":"Results","is_final":true,"speech_final":true,"start":1.2,"duration":0.8,"channel":{"alternatives":[{"transcript":"hello world","confidence":0.98}]}}"#;
        assert_eq!(
            DeepgramAdapter::parse_event(dg_res).unwrap(),
            DeepgramEvent::Results {
                transcript: "hello world".to_owned(),
                confidence: 0.98,
                is_final: true,
                speech_final: true,
                start_secs: 1.2,
                duration_secs: 0.8,
            }
        );
        assert_eq!(
            DeepgramAdapter::parse_event("{\"type\":\"UtteranceEnd\",\"last_word_end\":2.5}")
                .unwrap(),
            DeepgramEvent::UtteranceEnd {
                last_word_end_secs: 2.5
            }
        );

        let el_bos = ElevenLabsAdapter::bos_message(&ElevenLabsConfig::default());
        assert!(el_bos.contains("voice_settings"));
        let el_chunk = ElevenLabsAdapter::text_chunk("Hello caller! ", true, false);
        assert!(el_chunk.contains("\"try_trigger_generation\":true"));
        assert_eq!(ElevenLabsAdapter::eos_message(), "{\"text\":\"\"}");

        let tts_pcm = vec![500i16, -500, 1000, -1000];
        let tts_json = format!(
            "{{\"audio\":\"{}\",\"isFinal\":false}}",
            encode_pcm16_base64(&tts_pcm)
        );
        assert_eq!(
            ElevenLabsAdapter::parse_event(&tts_json).unwrap(),
            ElevenLabsEvent::AudioChunk {
                pcm: tts_pcm,
                is_final: false,
            }
        );
        assert_eq!(
            ElevenLabsAdapter::parse_event("{\"audio\":null,\"isFinal\":true}").unwrap(),
            ElevenLabsEvent::Final
        );
    }
}
