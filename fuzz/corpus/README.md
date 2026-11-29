# Fuzz seed corpora and regression inputs

Every fuzz crate (`fuzz/` for the `rtci` crate, `<crate>/fuzz/` for the others) may hold two
committed directories per target:

- `corpus/<target>/`: seed inputs. `cargo fuzz run <target>` starts from them, and so does the
  Fuzz workflow (`.github/workflows/fuzz.yml`). `corpus` stays in each fuzz crate's `.gitignore`
  so what a local run adds is not committed by accident: add a seed with `git add -f`.
- `regressions/<target>/`: inputs that once crashed a target, upstream crash cases, and edge
  cases worth keeping. Each crate's `src/fuzz_regressions_test.rs` replays every file there through
  `fuzz_oracles::<target>` (the function the fuzz target calls) in the ordinary test job, and the
  Fuzz workflow reads them as a second corpus. A crash becomes a named regression by dropping its
  input there (the target must be listed in `replay_tests!`; `scripts/check-fuzz-registry.py`
  fails otherwise).

Each file is named `<source>-<original name>`. Neither directory is published: a fuzz crate has
its own `Cargo.toml`, so `cargo package` leaves the whole `fuzz/` directory out of the crate.

## Sources

Only permissively licensed sources; each licence was read in the source's own checkout before
anything was copied, and its text is in `LICENSES/` (BSD-3-Clause requires the notice to travel
with redistributed copies). Downloaded files were read as bytes only; nothing from them was run.

| Source | URL | Commit | Licence | What was taken |
|---|---|---|---|---|
| libwebrtc | https://webrtc.googlesource.com/src (`test/fuzzers/corpora/`) | 75c5724e964fd411b36ba724301f42805ea497d6 | BSD-3-Clause (`LICENSES/libwebrtc-BSD-3-Clause.txt`) | `stun-corpus` (incl. `validator-crash-1.stun`, the crash its README mentions), `rtcp-corpus`, `rtp-corpus` (the two 256 KiB files left out), `sctp-packet-corpus`, `sdp-corpus` **without** `firefox-*.sdp` and `opera-*.sdp` (its README: "some manually gathered SDPs from Firefox and Opera") |
| usrsctp | https://github.com/sctplab/usrsctp (`fuzzer/CORPUS_*`) | c8aebc95f877c7d506942d84b40e3ae6e5cfc9c7 | BSD-3-Clause (`LICENSES/usrsctp-BSD-3-Clause.txt`) | `CORPUS_CONNECT`, `CORPUS_FRAGMENT`, `CORPUS_LISTEN` (inputs over 16 KiB left out). Their harness reads a control octet and then chunks it puts behind a common header; here the control octet is dropped and the chunks are used as they are (`chunks_roundtrip`), behind a common header with a valid CRC32c (packet targets), or framed for the association harnesses (`u16` length, one time-step octet, packet). Files named `clusterfuzz-testcase-*`, `crash-*`, `leak-*`, `timeout-*` are upstream crash cases and are also in `regressions/` |
| pion/stun | https://github.com/pion/stun (`testdata/fuzz/FuzzMessage`, `testdata/ex1_chrome.stun`) | fe32c51a48d6bfdfdb0ef5e1a8d314bae0cd533f | CC0-1.0 (`.reuse/dep5`: `testdata/fuzz/*`; `ex1_chrome.stun.license`) (`LICENSES/pion-CC0-1.0.txt`) | Go `go test fuzz v1` files decoded to raw bytes. Go replays `testdata/fuzz` on every `go test` as regression cases, so these are in `regressions/` too |
| pion/rtcp | https://github.com/pion/rtcp (`testdata/fuzz/FuzzUnmarshal`) | 98c66fcd1bcf7b9e1d0415de41b6e0171d2ec005 | CC0-1.0 (`.reuse/dep5`) | as pion/stun |
| pion/dtls | https://github.com/pion/dtls (`pkg/protocol/recordlayer/testdata/fuzz/FuzzRecordLayer`) | cbd82487bb9c827effc16c2589816527d3a604b6 | CC0-1.0 (`.reuse/dep5`) | as pion/stun (194 of 195; one file is not a single `[]byte`); handshake seeds are the bodies of its type-22 records |
| pion/turn | https://github.com/pion/turn (`internal/proto/testdata`) | 7bffbda6e8137fbfe15e239f8c3655ec4024d562 | CC0-1.0 (`*.hex.license`, `.reuse/dep5`) | `01_chromeallocreq.hex`, `02_chandata.hex`, `fuzz/FuzzChannelData` |
| aiortc | https://github.com/aiortc/aiortc (`tests/*.bin`) | 5f9b0d96bfe5acd80b132d36281bbebb4ef4699c | BSD-3-Clause (`LICENSES/aiortc-BSD-3-Clause.txt`) | `rtcp_*.bin`, `rtp*.bin`, `sctp_*.bin` captures; the `*invalid*`, `*truncated*`, `*padding*`, `*zero_length*`, `*bad_verification*` ones are also in `regressions/` |
| aioice | https://github.com/aiortc/aioice (`tests/data/*.bin`) | 531b47fe0c467e9863df8aafe51e21d93c1eccc3 | BSD-3-Clause (`LICENSES/aioice-BSD-3-Clause.txt`) | four STUN messages |
| coturn | https://github.com/coturn/coturn (`fuzzing/input/*_seed_corpus.zip`) | 919f18fae583571066bddb44e1aaff050de9ad0f | BSD-3-Clause (`LICENSES/coturn-BSD-3-Clause.txt`) | the STUN seeds of `FuzzStun` and `FuzzStunClient` (most duplicate libwebrtc's and were dropped) |
| rfc5769 | this repository, `rtci-stun/src/integrity/integrity_test.rs` | (in tree) | RFC 5769 sample messages | the four sample messages |
| rtci-tests | this repository: `rtci-rtp/src/packet/packet_test.rs`, `rtci-dtls/src/record_layer/record_layer_test.rs`, `rtci-dtls/src/handshake/handshake_test.rs` | (in tree) | MIT OR Apache-2.0 | the byte fixtures of those tests |
| rtci | written for this corpus | (in tree) | MIT OR Apache-2.0 | RTP padding edge cases (count 0 with P set; padding that is the whole payload), the DTLS Certificate that announces 16 MiB |

Left out: libwebrtc's `stun-response-corpus` (a structured harness encoding, not STUN
messages), `dependency_descriptor-corpus`, `mdns-corpus` and the media corpora (our targets
frame their input differently), pion/dtls `testdata/seed` (gob-encoded state), pion/stun
`testdata/frombrowsers.csv` (no licence annotation of its own), pion/sctp (no committed fuzz
inputs), and every source the test audit lists as not to be copied (packetdrill, tlsfuzzer,
rsdparsa, libdatachannel, libnice, Janus, webrtc-interop, stunner).

## Directories

3178 files, 934370 bytes in all (identical inputs within a directory are stored once).

| Directory | Files | Bytes | By source |
|---|---|---|---|
| `rtci-dtls/fuzz/corpus/handshake_handshake_message_certificate_unmarshal` | 1 | 10 | rtci 1 |
| `rtci-dtls/fuzz/corpus/handshake_mod_unmarshal` | 147 | 6175 | rtci-tests 1, pion-dtls 146 |
| `rtci-dtls/fuzz/corpus/handshake_roundtrip` | 147 | 6175 | rtci-tests 1, pion-dtls 146 |
| `rtci-dtls/fuzz/corpus/record_layer_mod_unmarshal` | 198 | 9106 | pion-dtls 194, rtci-tests 4 |
| `rtci-dtls/fuzz/corpus/record_roundtrip` | 198 | 9106 | pion-dtls 194, rtci-tests 4 |
| `rtci-dtls/fuzz/regressions/handshake_handshake_message_certificate_unmarshal` | 1 | 10 | rtci 1 |
| `rtci-dtls/fuzz/regressions/handshake_mod_unmarshal` | 1 | 53 | rtci-tests 1 |
| `rtci-dtls/fuzz/regressions/handshake_roundtrip` | 1 | 53 | rtci-tests 1 |
| `rtci-dtls/fuzz/regressions/record_layer_mod_unmarshal` | 198 | 9106 | pion-dtls 194, rtci-tests 4 |
| `rtci-dtls/fuzz/regressions/record_roundtrip` | 198 | 9106 | pion-dtls 194, rtci-tests 4 |
| `rtci-rtcp/fuzz/corpus/compound_packet_validate` | 87 | 2163 | libwebrtc 66, pion-rtcp 7, aiortc 14 |
| `rtci-rtcp/fuzz/corpus/packet_roundtrip` | 87 | 2163 | libwebrtc 66, pion-rtcp 7, aiortc 14 |
| `rtci-rtcp/fuzz/corpus/packet_unmarshal` | 87 | 2163 | libwebrtc 66, pion-rtcp 7, aiortc 14 |
| `rtci-rtcp/fuzz/corpus/packet_unmarshal_lenient` | 87 | 2163 | libwebrtc 66, pion-rtcp 7, aiortc 14 |
| `rtci-rtcp/fuzz/regressions/packet_roundtrip` | 14 | 582 | pion-rtcp 7, aiortc 7 |
| `rtci-rtcp/fuzz/regressions/packet_unmarshal` | 14 | 582 | pion-rtcp 7, aiortc 7 |
| `rtci-rtcp/fuzz/regressions/packet_unmarshal_lenient` | 14 | 582 | pion-rtcp 7, aiortc 7 |
| `rtci-rtp/fuzz/corpus/header_roundtrip` | 37 | 1941 | libwebrtc 6, aiortc 6, rtci-tests 25 |
| `rtci-rtp/fuzz/corpus/parse_packet` | 37 | 1941 | libwebrtc 6, aiortc 6, rtci-tests 25 |
| `rtci-rtp/fuzz/regressions/header_roundtrip` | 4 | 512 | rtci 2, aiortc 2 |
| `rtci-rtp/fuzz/regressions/parse_packet` | 4 | 512 | rtci 2, aiortc 2 |
| `rtci-sctp/fuzz/corpus/association_handle_chunks` | 155 | 78228 | libwebrtc 13, aiortc 16, usrsctp 126 |
| `rtci-sctp/fuzz/corpus/association_handle_chunks_interleaved` | 155 | 78228 | libwebrtc 13, aiortc 16, usrsctp 126 |
| `rtci-sctp/fuzz/corpus/chunks_roundtrip` | 155 | 75903 | libwebrtc 13, aiortc 16, usrsctp 126 |
| `rtci-sctp/fuzz/corpus/endpoint_handle_datagrams` | 156 | 78175 | libwebrtc 13, aiortc 17, usrsctp 126 |
| `rtci-sctp/fuzz/corpus/packet_roundtrip` | 156 | 77863 | libwebrtc 13, aiortc 17, usrsctp 126 |
| `rtci-sctp/fuzz/corpus/packet_unmarshal` | 156 | 77863 | libwebrtc 13, aiortc 17, usrsctp 126 |
| `rtci-sctp/fuzz/corpus/packet_unmarshal_fixed_checksum` | 156 | 77863 | libwebrtc 13, aiortc 17, usrsctp 126 |
| `rtci-sctp/fuzz/regressions/association_handle_chunks` | 34 | 59458 | usrsctp 34 |
| `rtci-sctp/fuzz/regressions/association_handle_chunks_interleaved` | 34 | 59458 | usrsctp 34 |
| `rtci-sctp/fuzz/regressions/chunks_roundtrip` | 34 | 58948 | usrsctp 34 |
| `rtci-sctp/fuzz/regressions/packet_roundtrip` | 38 | 59520 | usrsctp 34, aiortc 4 |
| `rtci-sctp/fuzz/regressions/packet_unmarshal` | 4 | 164 | aiortc 4 |
| `rtci-sctp/fuzz/regressions/packet_unmarshal_fixed_checksum` | 4 | 164 | aiortc 4 |
| `rtci-sdp/fuzz/corpus/description_roundtrip` | 55 | 28219 | libwebrtc 55 |
| `rtci-sdp/fuzz/corpus/description_session_unmarshal` | 55 | 28219 | libwebrtc 55 |
| `rtci-sdp/fuzz/regressions/description_roundtrip` | 4 | 6037 | libwebrtc 4 |
| `rtci-sdp/fuzz/regressions/description_session_unmarshal` | 4 | 6037 | libwebrtc 4 |
| `rtci-stun/fuzz/corpus/message_attributes` | 47 | 3722 | libwebrtc 16, pion-stun 19, aioice 4, coturn 8 |
| `rtci-stun/fuzz/corpus/message_roundtrip` | 47 | 3722 | libwebrtc 16, pion-stun 19, aioice 4, coturn 8 |
| `rtci-stun/fuzz/corpus/message_unmarshal_binary` | 47 | 3722 | libwebrtc 16, pion-stun 19, aioice 4, coturn 8 |
| `rtci-stun/fuzz/regressions/message_attributes` | 23 | 1108 | libwebrtc 1, pion-stun 18, rfc5769 4 |
| `rtci-stun/fuzz/regressions/message_roundtrip` | 23 | 1108 | libwebrtc 1, pion-stun 18, rfc5769 4 |
| `rtci-stun/fuzz/regressions/message_unmarshal_binary` | 23 | 1108 | libwebrtc 1, pion-stun 18, rfc5769 4 |
| `rtci-turn/fuzz/corpus/proto_attributes` | 51 | 5329 | libwebrtc 16, pion-stun 19, aioice 4, coturn 8, pion-turn 4 |
