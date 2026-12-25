import RtciFormal.Srtp
import RtciFormal.Sframe
import RtciFormal.SframeSender
import RtciFormal.Dtls
import RtciFormal.DtlsFlight
import RtciFormal.Ice
import RtciFormal.IcePacing
import RtciFormal.Sctp
import RtciFormal.TurnEbpf
import RtciFormal.TurnSecurity
import RtciFormal.RtpSync
import RtciFormal.Jsep
import RtciFormal.SfuFederation
import RtciFormal.SfuIsolation
import RtciFormal.Moq
import RtciFormal.Terminal
import RtciFormal.TraceMonitor

/-!
# `RtciFormal`: Lean 4 Formal Verification Suite for `rtci`

Root module importing all seventeen machine-checked RFC & protocol verification modules:
- `RtciFormal.Srtp`          — RFC 3711 / RFC 7714 (`rtci-srtp`)
- `RtciFormal.Sframe`        — RFC 9605 wire codec & anti-replay (`rtci-sframe`)
- `RtciFormal.SframeSender`  — RFC 9605 sender-side nonce-reuse impossibility & ratchet uniqueness (`rtci-sframe`)
- `RtciFormal.Dtls`          — RFC 9147 / RFC 5764 handshake & key-update separation (`rtci-dtls`)
- `RtciFormal.DtlsFlight`    — RFC 9147 flight retransmission termination & fragment reassembly bounds (`rtci-dtls`)
- `RtciFormal.Ice`           — RFC 8445 / RFC 7675 role conflict, nomination & consent (`rtci-ice`)
- `RtciFormal.IcePacing`     — RFC 8445 pacing, triggered-queue bounds & restart generation isolation (`rtci-ice`)
- `RtciFormal.Sctp`          — RFC 9260 / RFC 1982 (`rtci-sctp`)
- `RtciFormal.TurnEbpf`      — RFC 1071 / RFC 1624 / RFC 768 / RFC 8656 eBPF checksum & framing (`rtci-turn-ebpf`)
- `RtciFormal.TurnSecurity`  — RFC 8656 / RFC 6890 TURN SSRF, allocation auth, drain & amplification bounds (`rtci-turn`)
- `RtciFormal.RtpSync`       — RFC 3550 clock & sequence wraparound (`rtci-record`)
- `RtciFormal.Jsep`          — RFC 9429 / RFC 3264 signaling state machine (`rtci`)
- `RtciFormal.SfuFederation` — split-horizon cycle-free federation routing (`rtci-sfu`)
- `RtciFormal.SfuIsolation`  — single-node SFU room/tenant isolation, Dynacast, drain & seq rewrite (`rtci-sfu`)
- `RtciFormal.Moq`           — RFC 9000 §16 varint & group cache (`rtci-moq`)
- `RtciFormal.Terminal`      — `TrustGate` non-bypassability & `SurfaceManager` handoff (`rtci-terminal`)
- `RtciFormal.TraceMonitor`  — composed end-to-end WebRTC session trace monitor (`rtci`)
-/
