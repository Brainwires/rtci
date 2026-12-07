# Conformance status

The clause-by-clause audit of the workspace against the specifications WebRTC uses. It is a
self-audit, not an external certification: each row names the code and the test that proves it,
and mutation testing ([mutation-testing.md](mutation-testing.md)) checks that the tests fail
without the behaviour they cite. The figures below are checked against
[conformance/audit/COUNTS.md](conformance/audit/COUNTS.md) by CI (`scripts/audit-count.py
--check` and `scripts/behaviour-profiles.py --check`).

As of 2026-11-30 the workspace is audited clause by clause against 114 specifications (the W3C WebRTC
API, statistics, extensions, encoded transform and SVC specifications, and the IETF RFCs and drafts
WebRTC uses); every row names the code and the test that proves it. From
[conformance/audit/COUNTS.md](conformance/audit/COUNTS.md), of the rows that bind this engine:

| Level | Rows that apply | RFC behaviour tested | Tested as the default |
| --- | ---: | ---: | ---: |
| MUST | 5245 | 5244 (100.0 %) | 5204 (99.2 %) |
| SHOULD | 1074 | 1074 (100.0 %) | 1057 (98.4 %) |
| MAY | 612 | 513 (83.8 %) | 510 (83.3 %) |

"RFC behaviour tested" includes the clauses whose RFC behaviour is selected by a named setting because a
browser or a deployed peer cannot interoperate with it by default. 1 MUST rows are open (0 untested,
1 partial, 0 missing, none violated); each, with its class and reason, is in [conformance/audit/OPEN-MUST.md](conformance/audit/OPEN-MUST.md); what
is not implemented on purpose is in [conformance.md](conformance.md). Three defaults depart from a MUST
although a peer could take the RFC form; conformance.md ("Standing departures from a MUST") gives each one's
ground (the standards bodies' work, then libwebrtc, then a measurement in this repository) and the setting that
gives the RFC form (the `StrictRfc` profile sets all three): the formats of an answer (RFC 9429 section 5.3.1, whose
"MUST be added after all existing formats" the next bullet's "MAY include formats that are locally supported but not
present in the offer" contradicts: answers list only the offered formats, as libwebrtc's do;
`SettingEngineBuilder::with_answer_offered_formats_only(false)`), the H.264 de-interleaving order (**this default
does not follow RFC 6184 section 7.2**: PDON does not start at 0, which would deliver a stream's DON 0 last; libwebrtc
has no interleaved mode, so this is a choice of rtci's default profile; `MediaEngine::set_h264_literal_pdon(true)`)
and the RTP circuit breaker's packet size (RFC 8083 section 3; libwebrtc has no circuit breaker, so this is a choice
of rtci's default profile, on a measurement; `DefaultInterceptorOptions::circuit_breaker_packet_size`, the
`LastFrames` form). Known issues are tracked
in the repository's [issues](https://github.com/Brainwires/rtci/issues), security problems as
[SECURITY.md](../SECURITY.md) describes.
