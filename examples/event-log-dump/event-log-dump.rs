//! Inspects `rtci` event logs (`.rtcielog` / `.rtcievlog`, magic `RTCIELOG`) and production
//! flight-recorder traces (`.rtciflt`, magic `RTCIFLT1`), and optionally exports a Chrome
//! `chrome://webrtc-internals` JSON dump:
//!
//! ```text
//! cargo run --example event-log-dump -- call.rtcielog
//! cargo run --example event-log-dump -- incident.rtciflt
//! cargo run --example event-log-dump -- incident.rtciflt --events
//! cargo run --example event-log-dump -- incident.rtciflt --webrtc-internals-json
//! cargo run --example event-log-dump -- call.rtcielog --webrtc-internals-json > dump.json
//! ```

use rtci::observability::{
    EVENT_LOG_MAGIC, FLIGHT_RECORD_MAGIC, FlightReplayer, FlightTrace, RTCEventLog,
    RTCEventLogReader, WebRtcInternalsConfig, export_webrtc_internals_json,
};
use std::process::ExitCode;
use std::time::{Duration, UNIX_EPOCH};

fn print_usage() {
    eprintln!(
        "usage: event-log-dump <file.rtcielog | file.rtciflt> [--events] [--webrtc-internals-json]"
    );
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --events                 Also print every individual record of a .rtciflt trace");
    eprintln!(
        "  --webrtc-internals-json  Export a Chrome chrome://webrtc-internals JSON dump to stdout"
    );
    eprintln!("  -h, --help               Show this help message");
}

fn main() -> ExitCode {
    let mut path: Option<String> = None;
    let mut show_events = false;
    let mut export_internals = false;

    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            "--events" => show_events = true,
            "--webrtc-internals-json" => export_internals = true,
            other if other.starts_with('-') => {
                eprintln!("unknown option: {other}");
                print_usage();
                return ExitCode::from(2);
            }
            _ => {
                if path.is_some() {
                    eprintln!("unexpected extra positional argument: {arg}");
                    print_usage();
                    return ExitCode::from(2);
                }
                path = Some(arg);
            }
        }
    }

    let Some(path) = path else {
        print_usage();
        return ExitCode::from(2);
    };

    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("{path}: {err}");
            return ExitCode::FAILURE;
        }
    };

    if bytes.starts_with(&FLIGHT_RECORD_MAGIC) {
        handle_flight_trace(&path, &bytes, show_events, export_internals)
    } else if bytes.starts_with(&EVENT_LOG_MAGIC) {
        handle_event_log(&path, &bytes, export_internals)
    } else {
        eprintln!(
            "{path}: unrecognized file magic (expected RTCIELOG event log or RTCIFLT1 flight trace)"
        );
        ExitCode::FAILURE
    }
}

fn handle_event_log(path: &str, bytes: &[u8], export_internals: bool) -> ExitCode {
    if export_internals {
        let log = match RTCEventLog::decode(bytes) {
            Ok(log) => log,
            Err(err) => {
                eprintln!("{path}: {err}");
                return ExitCode::FAILURE;
            }
        };
        let json =
            export_webrtc_internals_json(Some(&log), &[], None, &WebRtcInternalsConfig::default());
        println!("{json}");
        return ExitCode::SUCCESS;
    }

    let reader = match RTCEventLogReader::new(bytes) {
        Ok(reader) => reader,
        Err(err) => {
            eprintln!("{path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let header = reader.header();
    match header.start_unix_micros {
        Some(micros) => {
            let start = UNIX_EPOCH + Duration::from_micros(micros);
            println!(
                "# rtci event log, format {}, started {micros} us after the Unix epoch ({start:?})",
                header.version
            );
        }
        None => println!(
            "# rtci event log, format {}, start time unknown",
            header.version
        ),
    }
    let mut records = 0usize;
    for record in reader {
        match record {
            Ok(record) => {
                records += 1;
                println!("{record}");
            }
            Err(err) => {
                eprintln!("{path}: after {records} records: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    println!("# {records} records");
    ExitCode::SUCCESS
}

fn handle_flight_trace(
    path: &str,
    bytes: &[u8],
    show_events: bool,
    export_internals: bool,
) -> ExitCode {
    let trace = match FlightTrace::decode(bytes) {
        Ok(trace) => trace,
        Err(err) => {
            eprintln!("{path}: {err}");
            return ExitCode::FAILURE;
        }
    };

    if export_internals {
        let json = export_webrtc_internals_json(
            None,
            &[],
            Some(&trace),
            &WebRtcInternalsConfig::default(),
        );
        println!("{json}");
        return ExitCode::SUCCESS;
    }

    let mut replayer = FlightReplayer::new(trace);
    let summary = replayer.summary();
    print!("{summary}");

    if show_events {
        println!("# events (chronological):");
        while let Some(rec) = replayer.next_event() {
            println!("{rec}");
        }
    }
    ExitCode::SUCCESS
}
