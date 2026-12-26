#![no_main]
//! Parser target: WebVTT caption parser (`parse_webvtt`, `parse_vtt_timestamp`, `WebVttWriter`),
//! CEA-608/708 `GA94` SEI extraction & injection for H.264/HEVC (`extract_cea_sei_h264`,
//! `extract_cea_sei_hevc`, `extract_cea_from_annex_b_h264`, `extract_cea_from_annex_b_hevc`),
//! and `CaptionMessage` JSON codec (`CaptionMessage::from_json` / `to_json`).

use libfuzzer_sys::fuzz_target;
use rtci_record::captions::{
    CaptionMessage, WebVttWriter, build_cea_sei_nalu_h264, build_cea_sei_nalu_hevc,
    cea608_decode_text, extract_cea_from_annex_b_h264, extract_cea_from_annex_b_hevc,
    extract_cea_sei_h264, extract_cea_sei_hevc, format_vtt_timestamp, parse_vtt_timestamp,
    parse_webvtt,
};

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }

    // 1. CEA-608/708 GA94 SEI parsers (raw NALU and Annex-B streams, H.264 and HEVC).
    for res in [
        extract_cea_sei_h264(data),
        extract_cea_sei_hevc(data),
        extract_cea_from_annex_b_h264(data),
        extract_cea_from_annex_b_hevc(data),
    ] {
        if let Ok(triplets) = res {
            let _ = cea608_decode_text(&triplets);
            if !triplets.is_empty() && triplets.len() <= 31 {
                if let Ok(nalu) = build_cea_sei_nalu_h264(&triplets) {
                    let reparsed = extract_cea_sei_h264(&nalu)
                        .expect("built H.264 CEA SEI NALU must re-extract");
                    assert_eq!(reparsed, triplets);
                }
                if let Ok(nalu) = build_cea_sei_nalu_hevc(&triplets) {
                    let reparsed = extract_cea_sei_hevc(&nalu)
                        .expect("built HEVC CEA SEI NALU must re-extract");
                    assert_eq!(reparsed, triplets);
                }
            }
        }
    }

    // 2. UTF-8 parsers: WebVTT cues/timestamps and CaptionMessage JSON.
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    if let Ok(ms) = parse_vtt_timestamp(text) {
        let formatted = format_vtt_timestamp(ms);
        let reparsed =
            parse_vtt_timestamp(&formatted).expect("formatted WebVTT timestamp must re-parse");
        assert_eq!(reparsed, ms);
    }

    if let Ok(cues) = parse_webvtt(text) {
        let mut writer = WebVttWriter::new();
        for cue in cues.into_iter().take(128) {
            let _ = writer.push_cue(cue);
        }
        let rendered = writer.render();
        let _ = parse_webvtt(&rendered);
    }

    if let Ok(msg) = CaptionMessage::from_json(text) {
        let json = msg.to_json();
        let reparsed =
            CaptionMessage::from_json(&json).expect("serialized CaptionMessage must re-parse");
        assert_eq!(reparsed, msg);
    }
});
