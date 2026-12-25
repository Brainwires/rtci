//! `rtci-cli`: Developer diagnostic and operations CLI for the `rtci` WebRTC stack.
//!
//! Zero-new-dependency tool covering five workflows:
//!
//! 1. `doctor` — inspect compiled `rtci` capabilities (DTLS 1.3, post-quantum hybrid key exchange,
//!    crypto backend, FIPS status, default codecs) and classify NAT mapping behavior via dual-STUN
//!    UDP probing from a shared socket.
//! 2. `turn-test` — live STUN Binding or authenticated TURN `Allocate` → `Refresh` (with optional
//!    RFC 8016 `MOBILITY-TICKET` check) → `Refresh(LIFETIME=0)` teardown over UDP or TCP.
//! 3. `sdp-inspect` — parse and summarize any SDP from a file or stdin (`-`), including BUNDLE
//!    groups, codecs/fmtp, ICE candidates, DTLS setup/fingerprints, simulcast RIDs, and
//!    `a=crypto:` SRTP-SDES attributes.
//! 4. `replay` — inspect production `.rtciflt` (`RTCIFLT1`) flight traces and `.rtcielog`
//!    (`RTCIELOG`) event logs, print summaries + detected anomalies, dump events, or export Chrome
//!    `chrome://webrtc-internals` JSON.
//! 5. `bench` — deterministic in-process `rtci` DTLS 1.3 + `X25519MLKEM768` + SCTP DataChannel
//!    loopback benchmark measuring handshake steps, message RTT (p50/p99), and bulk throughput.
#![forbid(unsafe_code)]

mod bench;
mod doctor;
mod replay;
mod sdp_inspect;
mod turn_probe;

use clap::{Parser, Subcommand};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "rtci-cli",
    version,
    about = "Developer diagnostic & operations CLI for the rtci WebRTC stack"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Inspect compiled rtci capabilities and probe STUN servers to classify NAT mapping behavior.
    Doctor(doctor::DoctorArgs),
    /// Run a live STUN Binding or authenticated TURN Allocate / Refresh / Mobility / Teardown test.
    #[command(name = "turn-test")]
    TurnTest(turn_probe::TurnTestArgs),
    /// Parse an SDP from a file or stdin ('-') and print a structured diagnostic breakdown.
    #[command(name = "sdp-inspect")]
    SdpInspect(sdp_inspect::SdpInspectArgs),
    /// Inspect .rtciflt flight traces or .rtcielog event logs and optionally export webrtc-internals JSON.
    Replay(replay::ReplayArgs),
    /// Run an in-process DTLS 1.3 + X25519MLKEM768 + SCTP DataChannel loopback benchmark.
    Bench(bench::BenchArgs),
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Doctor(args) => doctor::run(args),
        Command::TurnTest(args) => turn_probe::run(args),
        Command::SdpInspect(args) => sdp_inspect::run(args),
        Command::Replay(args) => replay::run(args),
        Command::Bench(args) => bench::run(args),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use clap::error::ErrorKind;

    #[test]
    fn cli_help_renders_all_subcommands() {
        let err = Cli::try_parse_from(["rtci-cli", "--help"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        let help = err.to_string();
        for name in ["doctor", "turn-test", "sdp-inspect", "replay", "bench"] {
            assert!(
                help.contains(name),
                "help missing subcommand `{name}`:\n{help}"
            );
        }
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_doctor_defaults_and_flags() {
        let cli = Cli::try_parse_from(["rtci-cli", "doctor"]).unwrap();
        match cli.command {
            Command::Doctor(args) => {
                assert_eq!(args.stun, doctor::DEFAULT_STUN_PRIMARY);
                assert_eq!(args.stun2, doctor::DEFAULT_STUN_SECONDARY);
                assert!(!args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "rtci-cli",
            "doctor",
            "--stun",
            "127.0.0.1:3478",
            "--stun2",
            "127.0.0.1:3479",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Doctor(args) => {
                assert_eq!(args.stun, "127.0.0.1:3478");
                assert_eq!(args.stun2, "127.0.0.1:3479");
                assert!(args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_turn_test_variants() {
        let cli = Cli::try_parse_from([
            "rtci-cli",
            "turn-test",
            "127.0.0.1:3478",
            "--transport",
            "tcp",
            "--user",
            "alice",
            "--pass",
            "wonderland",
            "--mobility",
        ])
        .unwrap();
        match cli.command {
            Command::TurnTest(args) => {
                assert_eq!(args.server, "127.0.0.1:3478");
                assert_eq!(args.transport, turn_probe::TurnTransport::Tcp);
                assert_eq!(args.user.as_deref(), Some("alice"));
                assert_eq!(args.pass.as_deref(), Some("wonderland"));
                assert!(args.secret.is_none());
                assert!(args.mobility);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "rtci-cli",
            "turn-test",
            "127.0.0.1:3478",
            "--secret",
            "shared-hmac-secret",
        ])
        .unwrap();
        match cli.command {
            Command::TurnTest(args) => {
                assert_eq!(args.transport, turn_probe::TurnTransport::Udp);
                assert_eq!(args.secret.as_deref(), Some("shared-hmac-secret"));
                assert!(!args.mobility);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_sdp_inspect_flags() {
        let cli = Cli::try_parse_from(["rtci-cli", "sdp-inspect", "-", "--json"]).unwrap();
        match cli.command {
            Command::SdpInspect(args) => {
                assert_eq!(args.path, "-");
                assert!(args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_replay_flags() {
        let cli = Cli::try_parse_from([
            "rtci-cli",
            "replay",
            "incident.rtciflt",
            "--events",
            "--webrtc-internals-json",
            "out.json",
        ])
        .unwrap();
        match cli.command {
            Command::Replay(args) => {
                assert_eq!(args.file.to_string_lossy(), "incident.rtciflt");
                assert!(args.events);
                assert_eq!(
                    args.webrtc_internals_json
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned()),
                    Some("out.json".to_owned())
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_bench_defaults_and_flags() {
        let cli = Cli::try_parse_from(["rtci-cli", "bench"]).unwrap();
        match cli.command {
            Command::Bench(args) => {
                assert_eq!(args.bytes, bench::DEFAULT_BENCH_BYTES);
                assert_eq!(args.msg_size, bench::DEFAULT_MSG_SIZE);
                assert!(!args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "rtci-cli",
            "bench",
            "--bytes",
            "131072",
            "--msg-size",
            "4096",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Bench(args) => {
                assert_eq!(args.bytes, 131_072);
                assert_eq!(args.msg_size, 4_096);
                assert!(args.json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
