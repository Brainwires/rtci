//! Prints an rtci event log (docs/observability.md), one record per line:
//!
//! ```text
//! cargo run --example event-log-dump -- call.rtcievlog
//! ```
//!
//! An application writes the log with `encode_event_log_header` and `RTCEventLogRecord::encode`
//! from what `RTCPeerConnection::poll_event_log` hands it:
//!
//! ```text
//! pc.enable_event_log(start, 10_000);
//! file.write_all(&encode_event_log_header(Some(unix_micros_of(start))))?;
//! // ... after each round of the connection's poll loop:
//! while let Some(record) = pc.poll_event_log() {
//!     let mut bytes = Vec::new();
//!     record.encode(&mut bytes);
//!     file.write_all(&bytes)?;
//! }
//! ```

use rtci::observability::RTCEventLogReader;
use std::process::ExitCode;
use std::time::{Duration, UNIX_EPOCH};

fn main() -> ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: event-log-dump <event log file>");
        return ExitCode::from(2);
    };
    let log = match std::fs::read(&path) {
        Ok(log) => log,
        Err(err) => {
            eprintln!("{path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match RTCEventLogReader::new(&log) {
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
