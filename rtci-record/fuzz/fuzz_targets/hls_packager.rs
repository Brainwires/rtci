#![no_main]
//! State-machine target: Low-Latency HLS (LL-HLS) CMAF packager (`LlHlsPackager`),
//! playlist generation (`media_playlist`, `master_playlist`, `render_master_playlist`),
//! and RFC 6381 codec string formatting (`rfc6381_codecs_string`).

use libfuzzer_sys::fuzz_target;
use rtci_record::{
    AudioTrackConfig, Fmp4Config, HlsConfig, HlsVariant, LlHlsPackager, VideoCodec,
    VideoTrackConfig, render_master_playlist, rfc6381_codecs_string,
};

fuzz_target!(|data: &[u8]| {
    if data.len() < 4 || data.len() > 64 * 1024 {
        return;
    }

    let video_codec = match data[0] % 5 {
        0 => Some(VideoCodec::H264),
        1 => Some(VideoCodec::H265),
        2 => Some(VideoCodec::Vp9),
        3 => Some(VideoCodec::Av1),
        _ => None,
    };
    let with_audio = (data[1] & 1) != 0 || video_codec.is_none();
    let low_latency = (data[1] & 2) != 0;
    let target_secs = f64::from((data[2] % 6).max(1));
    let part_secs = f64::from(((data[3] % 5).max(1)) as u32) * 0.2;
    let window = usize::from((data[1] >> 2) % 8).max(2);

    let video_cfg = video_codec.map(|c| VideoTrackConfig::new(c, 1280, 720));
    let audio_cfg = if with_audio {
        Some(AudioTrackConfig::opus(48_000, 2))
    } else {
        None
    };

    let fmp4_cfg = Fmp4Config::new(video_cfg, audio_cfg);
    let codecs_str = rfc6381_codecs_string(&fmp4_cfg);
    let _ = render_master_playlist(&[HlsVariant::new(2_000_000, codecs_str, "stream.m3u8")]);

    let hls_cfg = HlsConfig::new()
        .with_target_duration_secs(target_secs)
        .with_part_target_secs(part_secs.min(target_secs))
        .with_window_segments(window)
        .with_low_latency(low_latency);

    let Ok(mut packager) = LlHlsPackager::new(fmp4_cfg, hls_cfg) else {
        return;
    };

    let mut rest = &data[4..];
    let mut pts_ms: u64 = 0;
    let mut ops = 0usize;
    while rest.len() >= 3 && ops < 64 {
        let op = rest[0];
        let delta_ms = u64::from(rest[1]) * 10;
        let payload_len = usize::from(rest[2]).min(rest.len() - 3);
        let payload = &rest[3..3 + payload_len];
        rest = &rest[3 + payload_len..];

        // Allow both monotonic advances and occasional out-of-order timestamps.
        if (op & 0x80) == 0 {
            pts_ms = pts_ms.saturating_add(delta_ms);
        } else {
            pts_ms = pts_ms.saturating_sub(delta_ms);
        }

        match op & 0x03 {
            0 => {
                let is_keyframe = (op & 0x04) != 0;
                let _ = packager.push_video_frame_ms(pts_ms, is_keyframe, payload);
            }
            1 => {
                let _ = packager.push_audio_frame_ms(pts_ms, payload);
            }
            2 => {
                let _ = packager.media_playlist();
                let _ = packager.master_playlist("live.m3u8", 1_500_000);
            }
            _ => {
                let msn = u64::from(op >> 3);
                let _ = packager.can_serve_msn_part(msn, Some(u32::from(op & 7)));
                let _ = packager.get_segment(msn);
                let _ = packager.get_part(msn, u32::from(op & 7));
            }
        }
        ops += 1;
    }

    let _ = packager.finish();
    let _ = packager.media_playlist();
});
