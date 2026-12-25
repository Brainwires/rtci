//! Integration tests for crash-safe streaming recording, atomic file commits,
//! PCI-DSS redaction with SHA-256 hash-chained compliance audit logs, and
//! multi-participant legal recording.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rtci_record::{
    AudioTrackConfig, AuditError, AuditEventKind, ComplianceAuditLog, ContainerFormat,
    CrashSafeFileSink, FileSegmentSink, MultiTrackConfig, MultiTrackRecorder, ParticipantConfig,
    RecordError, RecordedSegment, Recorder, RecorderConfig, SegmentPolicy, StreamingRecorder,
    VideoCodec, VideoTrackConfig, recover_inprogress_segments, sha256, unix_ms_to_ntp,
};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut dir = std::env::temp_dir();
    dir.push(format!(
        "rtci_record_it_{name}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn integration_streaming_crash_recovery_three_gops_webm_and_fmp4() {
    for (format, codec) in [
        (ContainerFormat::Webm, VideoCodec::Vp9),
        (ContainerFormat::Fmp4, VideoCodec::H264),
    ] {
        let dir = temp_dir(&format!("crash_3gop_{}", format.file_extension()));
        let cfg = RecorderConfig::new(
            format,
            Some(VideoTrackConfig::new(codec, 1280, 720)),
            Some(AudioTrackConfig::opus(48_000, 2)),
        )
        .with_segment_policy(SegmentPolicy::unsegmented());

        let sink = CrashSafeFileSink::new(&dir, "rec").with_sync_per_fragment(true);
        {
            let mut rec = StreamingRecorder::new(cfg, sink).unwrap();
            // 3 complete GOPs flushed via subsequent keyframes + explicit flush_fragment()
            rec.push_video_frame(0, true, b"FRAME-G0-K").unwrap();
            rec.push_audio_frame(20, b"FRAME-G0-A").unwrap();
            rec.push_video_frame(33, false, b"FRAME-G0-P").unwrap();

            rec.push_video_frame(1000, true, b"FRAME-G1-K").unwrap();
            rec.push_audio_frame(1020, b"FRAME-G1-A").unwrap();

            rec.push_video_frame(2000, true, b"FRAME-G2-K").unwrap();
            rec.push_audio_frame(2020, b"FRAME-G2-A").unwrap();
            // Explicitly flush GOP 2 before simulated crash without calling finish()!
            rec.flush_fragment().unwrap();

            // Write an unflushed 4th GOP that simulates an in-flight GOP lost at kill -9.
            rec.push_video_frame(3000, true, b"FRAME-G3-LOST").unwrap();
        }

        // Also place a corrupt/unrecoverable `.inprogress` file (crashed mid-header) to ensure
        // recovery ignores unrecoverable debris without aborting salvage of valid segments.
        let corrupt = dir.join("corrupt_000001.webm.inprogress");
        fs::write(&corrupt, b"NOT-A-VALID-EBML-HEADER").unwrap();

        let recovered = recover_inprogress_segments(&dir).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].format, format);
        assert_eq!(recovered[0].complete_units, 3);
        assert_eq!(recovered[0].truncated_trailing_bytes, 0);
        assert!(corrupt.exists(), "corrupt header file left untouched");

        let data = fs::read(&recovered[0].path).unwrap();
        assert_eq!(sha256(&data), recovered[0].sha256);
        assert!(data.windows(10).any(|w| w == b"FRAME-G0-K"));
        assert!(data.windows(10).any(|w| w == b"FRAME-G1-K"));
        assert!(data.windows(10).any(|w| w == b"FRAME-G2-K"));
        assert!(!data.windows(13).any(|w| w == b"FRAME-G3-LOST"));

        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn integration_streaming_pci_dss_redaction_never_writes_sensitive_bytes_to_disk() {
    let dir = temp_dir("streaming_redaction");
    let cfg = RecorderConfig::new(
        ContainerFormat::Webm,
        Some(VideoTrackConfig::new(VideoCodec::Vp8, 640, 360)),
        Some(AudioTrackConfig::opus(48_000, 1)),
    )
    .with_segment_policy(SegmentPolicy::unsegmented());

    let sink = CrashSafeFileSink::new(&dir, "pci");
    let mut rec = Recorder::with_streaming_sink(cfg, sink).unwrap();

    rec.push_video_frame(0, true, b"BEFORE-REDACT-V").unwrap();
    rec.push_audio_frame(20, b"BEFORE-REDACT-A").unwrap();

    rec.pause_redaction("pci-dss-3.2-pan", 100);
    assert!(rec.is_redacting());
    rec.push_video_frame(500, true, b"CARD-4111-1111-1111-1111")
        .unwrap();
    rec.push_audio_frame(520, b"SPOKEN-CVV-842").unwrap();

    // Even the live .inprogress file on disk must contain ZERO redacted bytes!
    let inprog_bytes = fs::read(rec.active_inprogress_path().unwrap()).unwrap();
    assert!(!inprog_bytes.windows(4).any(|w| w == b"CARD"));
    assert!(!inprog_bytes.windows(6).any(|w| w == b"SPOKEN"));

    rec.resume_redaction(1000);
    assert!(!rec.is_redacting());
    rec.push_video_frame(1000, true, b"AFTER-REDACT-V").unwrap();
    rec.push_audio_frame(1020, b"AFTER-REDACT-A").unwrap();

    let sealed = rec.finish().unwrap().expect("sealed segment");
    let final_bytes = fs::read(&sealed.path).unwrap();
    assert_eq!(sha256(&final_bytes), sealed.sha256);
    assert_eq!(sealed.video_frames, 2);
    assert_eq!(sealed.audio_frames, 2);
    assert!(final_bytes.windows(15).any(|w| w == b"BEFORE-REDACT-V"));
    assert!(final_bytes.windows(14).any(|w| w == b"AFTER-REDACT-V"));
    assert!(!final_bytes.windows(4).any(|w| w == b"CARD"));
    assert!(!final_bytes.windows(6).any(|w| w == b"SPOKEN"));

    // Verify JSON export + reload + chain verification + tamper detection
    let audit_json = rec.audit_log().to_json();
    let reloaded = ComplianceAuditLog::from_json(&audit_json).unwrap();
    assert_eq!(reloaded.verify_chain(), Ok(()));
    assert!(
        reloaded
            .entries()
            .iter()
            .any(|e| matches!(e.kind, AuditEventKind::RedactionPaused { .. }))
    );
    assert!(
        reloaded
            .entries()
            .iter()
            .any(|e| matches!(e.kind, AuditEventKind::RedactionResumed))
    );

    // Flip 1 bit in reloaded log entry and confirm verification fails.
    let mut entries = reloaded.into_entries();
    entries[0].detail.push('x');
    assert_eq!(
        ComplianceAuditLog::from_entries(entries).verify_chain(),
        Err(AuditError::HashMismatch { seq: 0 })
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn integration_atomic_file_segment_sink_integrity_and_zero_tmp_files() {
    let dir = temp_dir("atomic_sink_it");
    let sink = FileSegmentSink::new(&dir, "legal");

    let payload: Vec<u8> = (0..8192).map(|i| ((i * 31) & 0xFF) as u8).collect();
    let seg = RecordedSegment {
        sequence: 7,
        start_ms: 14_000,
        duration_ms: 2_000,
        format: ContainerFormat::Webm,
        data: payload.clone(),
        video_frames: 60,
        audio_frames: 100,
    };

    let written = sink.write_segment(&seg).unwrap();
    assert_eq!(fs::read(&written).unwrap(), payload);

    // Ensure no `.tmp` files remain in the output directory.
    let entries: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["legal_000007.webm"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn integration_fmp4_recovery_trims_orphan_moof_without_mdat() {
    let dir = temp_dir("orphan_moof");
    let cfg = RecorderConfig::new(
        ContainerFormat::Fmp4,
        Some(VideoTrackConfig::new(VideoCodec::H264, 640, 360)),
        None,
    );
    let sink = CrashSafeFileSink::new(&dir, "orphan");
    {
        let mut rec = StreamingRecorder::new(cfg, sink).unwrap();
        rec.push_video_frame(0, true, b"GOP0-VALID").unwrap();
        rec.flush_fragment().unwrap();
    }

    let inprog = dir.join("orphan_000000.mp4.inprogress");
    let valid_len_before = fs::metadata(&inprog).unwrap().len();
    // Append a synthetic orphan `moof` box (size=16, type="moof", 8 dummy bytes) with no `mdat`!
    {
        let mut f = OpenOptions::new().append(true).open(&inprog).unwrap();
        let mut orphan_moof = Vec::new();
        orphan_moof.extend_from_slice(&16u32.to_be_bytes());
        orphan_moof.extend_from_slice(b"moof");
        orphan_moof.extend_from_slice(&[0u8; 8]);
        f.write_all(&orphan_moof).unwrap();
    }

    let recovered = recover_inprogress_segments(&dir).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].bytes, valid_len_before);
    assert_eq!(recovered[0].truncated_trailing_bytes, 16);
    assert_eq!(recovered[0].complete_units, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn integration_multitrack_dual_and_three_party_recording_manifest() {
    let origin_ms = 1_770_000_000_500u64;
    let mut rec = MultiTrackRecorder::new(MultiTrackConfig::new("legal-case-99", origin_ms));

    let cfg = || {
        RecorderConfig::new(
            ContainerFormat::Webm,
            Some(VideoTrackConfig::new(VideoCodec::Vp9, 1280, 720)),
            Some(AudioTrackConfig::opus(48_000, 2)),
        )
    };

    rec.add_participant(
        ParticipantConfig::new("agent", cfg())
            .with_role("agent")
            .with_video_ssrc(0xAA01)
            .with_audio_ssrc(0xAA02),
    )
    .unwrap();
    rec.add_participant(
        ParticipantConfig::new("caller", cfg())
            .with_role("caller")
            .with_video_ssrc(0xBB01)
            .with_audio_ssrc(0xBB02),
    )
    .unwrap();
    rec.add_participant(
        ParticipantConfig::new("supervisor", cfg())
            .with_role("supervisor")
            .with_video_ssrc(0xCC01)
            .with_audio_ssrc(0xCC02),
    )
    .unwrap();

    // Unknown SSRC / participant errors work as expected
    assert!(matches!(
        rec.push_audio_rtp_by_ssrc(0xDEAD, 0, Duration::ZERO, b"x"),
        Err(RecordError::UnknownSsrc(0xDEAD))
    ));
    assert!(matches!(
        rec.pause_participant_redaction("nobody", "r", 0),
        Err(RecordError::UnknownParticipant(_))
    ));

    // Synchronized RTP pushes across 3 participants with staggered join offsets
    rec.push_video_rtp_by_ssrc(0xAA01, 1000, Duration::from_millis(0), true, b"AGENT-V0")
        .unwrap();
    rec.push_audio_rtp_by_ssrc(0xAA02, 2000, Duration::from_millis(0), b"AGENT-A0")
        .unwrap();

    rec.push_video_rtp_by_ssrc(0xBB01, 3000, Duration::from_millis(250), true, b"CALLER-V0")
        .unwrap();
    rec.push_audio_rtp_by_ssrc(0xBB02, 4000, Duration::from_millis(250), b"CALLER-A0")
        .unwrap();

    rec.push_video_rtp_by_ssrc(0xCC01, 5000, Duration::from_millis(500), true, b"SUP-V0")
        .unwrap();

    // Per-participant pause on caller, then call-wide pause, then resume both
    rec.pause_participant_redaction("caller", "ssn-disclosure", 600)
        .unwrap();
    rec.push_audio_rtp_by_ssrc(
        0xBB02,
        4000 + 24_000,
        Duration::from_millis(750),
        b"SSN-123",
    )
    .unwrap();
    rec.push_audio_rtp_by_ssrc(
        0xAA02,
        2000 + 36_000,
        Duration::from_millis(750),
        b"AGENT-OK",
    )
    .unwrap();

    rec.pause_all_redaction("compliance-hold", 900);
    rec.push_audio_rtp_by_ssrc(
        0xAA02,
        2000 + 48_000,
        Duration::from_millis(1000),
        b"HOLD-SECRET",
    )
    .unwrap();
    rec.resume_all_redaction(1200);
    rec.resume_participant_redaction("caller", 1200).unwrap();

    rec.push_audio_rtp_by_ssrc(
        0xBB02,
        4000 + 48_000,
        Duration::from_millis(1250),
        b"CALLER-DONE",
    )
    .unwrap();

    let (segments, manifest) = rec.finish(1500).unwrap();
    assert_eq!(segments.len(), 3);
    assert_eq!(manifest.verify(), Ok(()));
    assert_eq!(manifest.ntp_origin, unix_ms_to_ntp(origin_ms));

    // Check synchronized wall-clock timestamps per participant
    let seg_by_id = |id: &str| {
        segments
            .iter()
            .find(|s| s.participant_id == id)
            .expect("participant segment")
    };
    assert_eq!(seg_by_id("agent").wall_clock_start_ms, origin_ms);
    assert_eq!(seg_by_id("caller").wall_clock_start_ms, origin_ms + 250);
    assert_eq!(seg_by_id("supervisor").wall_clock_start_ms, origin_ms + 500);

    // Zero sensitive bytes in any participant segment
    for seg in &segments {
        assert!(!seg.segment.data.windows(3).any(|w| w == b"SSN"));
        assert!(!seg.segment.data.windows(11).any(|w| w == b"HOLD-SECRET"));
    }

    // Tampering with embedded audit log is caught by manifest.verify()
    let mut tampered = manifest.clone();
    let mut entries = tampered.audit_log.into_entries();
    entries[0].ts_ms += 1;
    tampered.audit_log = ComplianceAuditLog::from_entries(entries);
    assert_eq!(tampered.verify(), Err(AuditError::HashMismatch { seq: 0 }));
}
