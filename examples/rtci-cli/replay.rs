//! `rtci-cli replay`: inspect `.rtciflt` (`RTCIFLT1`) flight traces and `.rtcielog` (`RTCIELOG`)
//! event logs, detect anomalies, dump chronological events, and export Chrome
//! `chrome://webrtc-internals` JSON dumps.

use anyhow::{Context, Result, bail};
use clap::Args;
#[cfg(test)]
use rtci::observability::FlightSummary;
use rtci::observability::{
    EVENT_LOG_MAGIC, FLIGHT_RECORD_MAGIC, FlightReplayer, FlightTrace, RTCEventLog,
    RTCEventLogReader, WebRtcInternalsConfig, export_webrtc_internals_json,
};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

#[derive(Debug, Args)]
pub(crate) struct ReplayArgs {
    /// Path to a `.rtciflt` flight trace or `.rtcielog` event log.
    pub(crate) file: PathBuf,

    /// Dump every chronological event record after the summary.
    #[arg(long)]
    pub(crate) events: bool,

    /// Export a Chrome `chrome://webrtc-internals` JSON dump to `<out.json>` (or `-` for stdout).
    #[arg(long = "webrtc-internals-json", value_name = "OUT_JSON")]
    pub(crate) webrtc_internals_json: Option<PathBuf>,
}

/// Output produced by inspecting a trace or event log.
#[derive(Debug)]
pub(crate) struct ReplayOutput {
    pub(crate) text: String,
    #[cfg(test)]
    pub(crate) summary: Option<FlightSummary>,
    pub(crate) internals_json: Option<String>,
}

pub(crate) fn inspect_bytes(
    bytes: &[u8],
    show_events: bool,
    want_internals_json: bool,
) -> Result<ReplayOutput> {
    if bytes.starts_with(&FLIGHT_RECORD_MAGIC) {
        let trace = FlightTrace::decode(bytes).context("failed to decode RTCIFLT1 flight trace")?;
        let internals_json = if want_internals_json {
            Some(export_webrtc_internals_json(
                None,
                &[],
                Some(&trace),
                &WebRtcInternalsConfig::default(),
            ))
        } else {
            None
        };

        let mut replayer = FlightReplayer::new(trace);
        let summary = replayer.summary();
        let mut text = format!("{summary}");
        if show_events {
            text.push_str("# events (chronological):\n");
            while let Some(rec) = replayer.next_event() {
                text.push_str(&format!("{rec}\n"));
            }
        }
        Ok(ReplayOutput {
            text,
            #[cfg(test)]
            summary: Some(summary),
            internals_json,
        })
    } else if bytes.starts_with(&EVENT_LOG_MAGIC) {
        let internals_json = if want_internals_json {
            let log = RTCEventLog::decode(bytes).context("failed to decode RTCIELOG event log")?;
            Some(export_webrtc_internals_json(
                Some(&log),
                &[],
                None,
                &WebRtcInternalsConfig::default(),
            ))
        } else {
            None
        };

        let reader =
            RTCEventLogReader::new(bytes).context("failed to open RTCIELOG event log reader")?;
        let header = reader.header();
        let mut text = match header.start_unix_micros {
            Some(micros) => {
                let start = UNIX_EPOCH + Duration::from_micros(micros);
                format!(
                    "# rtci event log, format {}, started {micros} us after the Unix epoch ({start:?})\n",
                    header.version
                )
            }
            None => format!(
                "# rtci event log, format {}, start time unknown\n",
                header.version
            ),
        };
        let mut records = 0usize;
        for record in reader {
            let record = record.with_context(|| format!("after {records} records"))?;
            records += 1;
            if show_events || !want_internals_json {
                text.push_str(&format!("{record}\n"));
            }
        }
        text.push_str(&format!("# {records} records\n"));

        Ok(ReplayOutput {
            text,
            #[cfg(test)]
            summary: None,
            internals_json,
        })
    } else {
        bail!("unrecognized file magic (expected RTCIFLT1 flight trace or RTCIELOG event log)");
    }
}

pub(crate) fn run(args: ReplayArgs) -> Result<()> {
    let bytes = std::fs::read(&args.file)
        .with_context(|| format!("failed to read `{}`", args.file.display()))?;
    let output = inspect_bytes(&bytes, args.events, args.webrtc_internals_json.is_some())?;

    if let Some(out_path) = &args.webrtc_internals_json {
        let json = output
            .internals_json
            .as_deref()
            .context("webrtc-internals export missing")?;
        if out_path.as_os_str() == "-" {
            println!("{json}");
            return Ok(());
        }
        std::fs::write(out_path, json)
            .with_context(|| format!("failed to write `{}`", out_path.display()))?;
        print!("{}", output.text);
        eprintln!(
            "wrote chrome://webrtc-internals JSON ({} bytes) to {}",
            json.len(),
            out_path.display()
        );
    } else {
        print!("{}", output.text);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtci::observability::{
        ApiCallKind, FlightAnomalyKind, FlightRecorder, FlightRecorderConfig, FlightRole,
        SessionHeader,
    };

    fn build_sample_flight_trace() -> Vec<u8> {
        let mut recorder = FlightRecorder::with_header(
            FlightRecorderConfig::default(),
            SessionHeader {
                seed: 42,
                role: FlightRole::Offerer,
                created_unix_ms: 1_700_000_000_000,
                profile: "chrome".to_owned(),
            },
        );
        recorder.record_api_call(0, ApiCallKind::CreateOffer);
        recorder.record_inbound_datagram(10_000, 1, 2, None, &[0x80, 0x60, 0x00, 0x01]);
        // Normal BWE followed by sharp collapse (>50% drop) to trigger BweCollapse anomaly.
        recorder.record_bwe_sample(100_000, 2_000_000, 25_000, 0, 0);
        recorder.record_bwe_sample(200_000, 400_000, 120_000, 40, 5);
        // Prolonged packet gap (>2s) to trigger ProlongedPacketGap anomaly.
        recorder.record_inbound_datagram(3_500_000, 1, 2, None, &[0x80, 0x60, 0x00, 0x02]);
        // ICE disconnection marker.
        recorder.record_state_marker(3_600_000, "ice_connection_state", "disconnected");
        recorder.encode()
    }

    #[test]
    fn replay_summarizes_anomalies_and_exports_webrtc_internals_json() {
        let encoded = build_sample_flight_trace();
        let output = inspect_bytes(&encoded, true, true).expect("replay inspect");

        let summary = output.summary.expect("FlightSummary present");
        assert!(
            summary
                .anomalies
                .iter()
                .any(|a| matches!(a.kind, FlightAnomalyKind::BweCollapse { .. })),
            "expected BweCollapse anomaly in {:?}",
            summary.anomalies
        );
        assert!(
            summary
                .anomalies
                .iter()
                .any(|a| matches!(a.kind, FlightAnomalyKind::ProlongedPacketGap { .. })),
            "expected ProlongedPacketGap anomaly in {:?}",
            summary.anomalies
        );
        assert!(
            summary
                .anomalies
                .iter()
                .any(|a| matches!(a.kind, FlightAnomalyKind::IceDisconnect { .. })),
            "expected IceDisconnect anomaly in {:?}",
            summary.anomalies
        );

        assert!(output.text.contains("RTCIFLT1"));
        assert!(output.text.contains("BWE collapse"));
        assert!(output.text.contains("# events (chronological):"));

        let json_str = output.internals_json.expect("internals JSON exported");
        let parsed: serde_json::Value =
            serde_json::from_str(&json_str).expect("valid webrtc-internals JSON");
        assert!(parsed.get("PeerConnections").is_some());
    }

    #[test]
    fn replay_writes_webrtc_internals_file() {
        let encoded = build_sample_flight_trace();
        let dir = std::env::temp_dir().join(format!("rtci-cli-replay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let trace_path = dir.join("incident.rtciflt");
        let out_json = dir.join("internals.json");
        std::fs::write(&trace_path, &encoded).unwrap();

        run(ReplayArgs {
            file: trace_path.clone(),
            events: false,
            webrtc_internals_json: Some(out_json.clone()),
        })
        .expect("replay run");

        let written = std::fs::read_to_string(&out_json).expect("read exported json");
        let parsed: serde_json::Value = serde_json::from_str(&written).expect("valid JSON");
        assert!(parsed.get("PeerConnections").is_some());

        let _ = std::fs::remove_file(&trace_path);
        let _ = std::fs::remove_file(&out_json);
        let _ = std::fs::remove_dir(&dir);
    }
}
