# Conformance status

This page says how closely rtci follows the specifications WebRTC is built on, and how that is
checked.

**How it is checked.** Every requirement of every specification rtci implements (each MUST,
SHOULD and MAY) is a row in an audit table under [conformance/audit/](conformance/audit/). Each
row names the code that does what the requirement asks and the test that shows it. Mutation
testing ([mutation-testing.md](mutation-testing.md)) then changes the code on purpose and checks
that those tests fail. This is the project's own audit, not an external certification. CI checks
the figures on this page against [conformance/audit/COUNTS.md](conformance/audit/COUNTS.md)
(`scripts/audit-count.py --check` and `scripts/behaviour-profiles.py --check`).

**The figures.** As of 2026-11-30 the workspace is audited clause by clause against 114 specifications:
the W3C WebRTC API and its statistics, extensions, encoded transform and SVC specifications, and
the IETF RFCs and drafts WebRTC uses. Of the rows that apply to this engine:

| Level | Rows that apply | RFC behaviour tested | Tested as the default |
| --- | ---: | ---: | ---: |
| MUST | 5245 | 5244 (100.0 %) | 5204 (99.2 %) |
| SHOULD | 1074 | 1074 (100.0 %) | 1057 (98.4 %) |
| MAY | 612 | 513 (83.8 %) | 510 (83.3 %) |

- *RFC behaviour tested*: the requirement is implemented and tested. This includes requirements
  that are off by default and turned on by a named setting, because a browser or another
  deployed peer cannot work with them.
- *Tested as the default*: the requirement is implemented, tested, and what rtci does out of the
  box.

**What is still open.** Open MUST rows: 1 (0 untested, 1 partial, 0 missing, none violated).
[conformance/audit/OPEN-MUST.md](conformance/audit/OPEN-MUST.md) lists it with the reason. What
rtci leaves out on purpose is in [conformance.md](conformance.md).

**Where the default differs from a MUST.** Three defaults depart from a MUST even though a peer
could take the RFC form. Each has a setting that gives the RFC form, and the `StrictRfc` profile
sets all three. conformance.md ("Standing departures from a MUST") gives the reasons: what the
standards bodies are working on, then what libwebrtc does, then a measurement in this
repository.

- The formats listed in an answer (RFC 9429 section 5.3.1). Two sentences of the RFC contradict
  each other: one says other formats "MUST be added after all existing formats", the next that
  an answer "MAY include formats that are locally supported but not present in the offer".
  rtci's answers list only the offered formats, as libwebrtc's do. Setting: `SettingEngineBuilder::with_answer_offered_formats_only(false)`.
- The H.264 de-interleaving order. **This default does not follow RFC 6184 section 7.2**: PDON
  (the previous decoding order number) does not start at 0, because starting at 0 would deliver a
  stream's DON 0 last. It matters only for H.264 in interleaved mode, which libwebrtc does not
  have. Setting: `MediaEngine::set_h264_literal_pdon(true)`.
- The packet size the RTP circuit breaker assumes (RFC 8083 section 3). libwebrtc has no circuit
  breaker; rtci's default comes from a measurement. Setting:
  `DefaultInterceptorOptions::circuit_breaker_packet_size` (the `LastFrames` form).

Known issues are tracked in the repository's [issues](https://github.com/Brainwires/rtci/issues),
security problems as [SECURITY.md](../SECURITY.md) describes.
