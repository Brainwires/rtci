# Clause audit: verdicts and classes

The rules every table in this directory follows. `scripts/audit-count.py` counts the tables
(`COUNTS.md`); `scripts/open-must.py` lists the open MUST rows with their class (`OPEN-MUST.md`).
Both run in CI with `--check`.

## Rows

One file per specification: title, version or date, a totals block, then one table

    | ID | § | Level | Clause (short paraphrase) | Verdict | Code | Test | Note |

IDs are `<SPEC>-<§>-<n>` and stable. The level is the clause's RFC 2119 keyword (MUST counts MUST,
MUST NOT, SHALL, SHALL NOT, REQUIRED; SHOULD counts SHOULD, SHOULD NOT, (NOT) RECOMMENDED; MAY
counts MAY, OPTIONAL), or `proc` / `DESC` for a procedure step. Every normative clause that binds
an implementation of the kind this engine is (endpoint; client for TURN and STUN) is a row; for
W3C specifications, the algorithm steps and API-observable requirements that apply to the engine
under the JavaScript API.

A test named in the Test cell of a MUST or SHOULD row is backticked (`name`, `file.rs::name`), and
`scripts/check-test-inventory.py --check` (CI) fails when such a name is no `fn`, module, fuzz
target or field in the tree, or a `file.rs::name` is a `fn` only in files of another name: a
renamed or deleted test cannot stay cited. It checks that the name exists, not what the test
asserts.

## Verdicts

A verdict is decided by reading the code and the test, not names or comments. When unsure, the
lower verdict; never round up. A row is never relabelled to make a number look better: a verdict
states something true and checkable.

| Verdict | Meaning |
|---|---|
| `tested` | Implemented, and a test that would fail if the behaviour broke exercises production code. |
| `setting` | The clause's behaviour is implemented and has a test that fails without it; it is selected by the named setting; the default differs on one of the grounds of "Grounds for a default that is not the RFC text" below, cited: the standards bodies' current work, libwebrtc as shipped in Chrome (source path and revision), or a named test of the repository that measured it worse ("measured", below); a browser cell or deployed peer that cannot interoperate with the RFC form is libwebrtc's (or that peer's) behaviour cited the same way. |
| `conflict` | Two specifications conflict for this endpoint: the clause's behaviour is implemented and has a test that fails without it, selected by the named setting; the other specification's form, which governs this endpoint (a W3C specification of the JavaScript API the engine is under, or RFC 9429 for a JSEP endpoint), is the default and has a test of its own. Since 2026-11-29 also two clauses of one specification that contradict each other, under the four conditions below. |
| `untested` | Implemented, no such test (or the test is hollow: it asserts constants or mocks the unit). |
| `partial` | Some of it is implemented; the note says what is missing. |
| `missing` | Not implemented. A clause listed as "Not implemented, on purpose" is still `missing`. |
| `violated` | The code does the opposite. |
| `n/a` | Does not bind this engine; the note says why (sans-I/O, server role, the application's job, superseded for this kind of endpoint by a named clause, ...). |

A MUST row that is newly given `tested`, or re-judged and left `tested`, records its mutation
evidence in the Note (test audit, 2026-11-29): the mutation branch and its run
(`mut/<branch>` at its SHA, the run id), the test it made fail named, or a `mutants.yml` run id
in which no mutant of the code the row names was missed (`docs/mutation-testing.md`). Without
it the verdict is not `tested`: a test that has never been seen to fail is not known to "fail
if the behaviour broke". A recorded mutation that the row's test survives, or a missed mutant
of a cargo-mutants run in the behaviour the row is about, re-judges the row (`untested`, the
mutant named) until a test catches it. Rows given `tested` before this rule are not relabelled
for lacking the record; they are re-judged when a run finds a survivor in their code.

A `setting` row's note starts in this form, which `audit-count.py` checks:

    Setting: `SettingEngineBuilder::with_x(true)`. RFC test: `tests/x.rs::the_rfc_form`.
    Default differs: <the cell or peer> cannot interoperate with it: <its error>. <rest>

or `Default differs: <the standards work, or libwebrtc's form with the source path and
revision>. <rest>` (the "Grounds" section below; amended 2026-11-30, coordinator ruling on
RFC7714-7.2-1).

The setting's last path segment must be a `fn` in the Rust sources and each test must exist (as
`scripts/check-test-inventory.py` finds tests). The test must run the RFC form (the setting
turned to it) and fail without it, which is checked by mutation before the verdict is given.

One more kind of evidence makes a `setting` (recorded in audit-5): **measured**. The
RFC or draft form is implemented, has its own mutation-checked test and is selected by the named
setting, and it is not the default because a recorded measurement on the repository's own
congestion or impairment tests shows it performs worse. The note then reads

    Setting: `X::with_y(..)`. RFC test: `path.rs::the_rfc_form`.
    Default differs: measured by `path.rs::the_measurement`: <the numbers, both forms>. <rest>

and `audit-count.py --check` requires the word "measured", the setting, the RFC test and the
measurement test to exist, and numbers. A setting whose default differs for another reason (a
design rule, a specification conflict, performance that no repository test measures) is not
`setting`: the row stays `partial` until the default changes, or one of the grounds of "Grounds
for a default that is not the RFC text" (standards-body work, libwebrtc's shipped behaviour
with its source cited, a failing cell or peer, or such a measurement) is named.

A `conflict` row's note starts in this form, which `audit-count.py` checks the same way (the
setting is a `fn`, both tests exist):

    Setting: `SettingEngineBuilder::with_x(true)`. RFC test: `tests/x.rs::the_rfc_form`.
    Default test: `tests/x.rs::the_w3c_form`. Default differs: W3C <spec section> requires
    <what it requires>. <rest>

(or `Default differs: RFC 9429 <section> requires ...`). It is for a clause whose behaviour a
W3C specification (webrtc-pc, webrtc-extensions, ...) or, for a JSEP endpoint, RFC 9429
contradicts for the same observable state; both forms are tested by mutation before the verdict
is given.

**Amended 2026-11-29 (recorded that day, under the contradiction rule of 2026-11-27 below;
must-3):** `conflict` also covers two clauses of the same
specification that contradict each other for the same observable state, so that a
contradiction settled by the contradiction rule has a verdict to record it. Reason: RFC 6347
section 4.2.1 says a DTLS 1.2 server SHOULD put DTLS 1.0 in a HelloVerifyRequest and MUST put
the version of its ServerHello there; no implementation meets both, and before this amendment
the clause the default did not follow could only stay `partial` whatever the evidence. All
four conditions hold before the verdict is given:

1. the contradiction is a row of `docs/conformance/spec-issues.md` that quotes both clauses;
2. both forms are implemented and each has a test that fails without it (mutation evidence);
3. the governing form, the default, is the one the contradiction rule picks, and the note cites
   the evidence. A Verified erratum is the text and settles it (there is then no contradiction
   to record). Absent one, **a MUST outranks a SHOULD (or MAY) of the same section** (RFC
   2119: MUST is "an absolute requirement", SHOULD admits "valid reasons in particular
   circumstances to ignore" it; rule recorded 2026-11-29): that is the governing form unless current draft work or the working
   group's tracker says otherwise, and the note cites what was checked. A Reported
   (unverified) erratum alone is not enough to set that precedence aside: it needs evidence
   independent of it too (the specification's own text, a successor or bis document, the
   working group's decision);
4. the other form is selected by a named setting.

The note names the specification itself as the one that governs and the spec-issues row, and
gives the evidence after `Evidence:`:

    Setting: `ConfigBuilder::with_x(..)`. RFC test: `x_test.rs::the_other_form`.
    Default test: `x_test.rs::the_governing_form`. Default differs: RFC 6347 4.2.1 governs by
    its MUST sentence (spec-issues.md row 26). Evidence: <cited>. <rest>

`audit-count.py --check` requires, for a `conflict` row whose governing specification is the
row's own, the spec-issues row (it must exist and name the row) and `Evidence:`. A row whose only
reason is interoperability is `setting`; one where the clause simply does not bind the engine is
`n/a`. A `conflict` row is listed in `OPEN-MUST.md` with class E.

`COUNTS.md` reports two figures per level, over the rows that apply (all but `n/a`): "RFC
behaviour tested" (`tested` + `setting` + `conflict`) and "tested as the default" (`tested`).

A `setting` row's setting is governed by the behaviour profiles (`docs/behaviour-profiles.md`):
`BehaviourProfile::StrictRfc` turns every such setting to the RFC form at once (with the RFC
SHOULDs the default departs from for the same reason), while `Rfc`, the default, keeps the
interoperable form. A new `setting` row's setting needs a `StrictRfc` value in
`src/peer_connection/configuration/behaviour_profile.rs`: the profile's completeness test fails a
setting that has no entry there. `StrictRfc` does not interoperate with browsers; it exists to run
the RFC forms together.

## Key erasure inside a dependency

Owner ruling, 2026-11-29 (verbatim: "If [they] are overwriting the same heap memory space before
deallocating it, this is DONE!"; and "I can't have a MUST that can't be closed"). A clause that
requires key material to be erased (RFC 7714 section 13.1, "All keys MUST be properly erased when
no longer needed") is met for memory inside a dependency (a crypto provider's own allocations)
when the dependency, at the version the workspace resolves, overwrites that memory before
releasing it. The row cites, for every key-holding object the engine causes the dependency to
create, where the memory lives and the lines that overwrite it (file, line, a short quote), and
the evidence class of each, in the words of the behaviour-profile table:

- **observed**: a test of this repository sees the memory at the moment it is released (the
  engine's own memory and every Rust-allocator block: the heap tests; a dependency's C heap: a
  test that hooks its release path, such as `rtci-crypto/tests/aws_lc_heap_erasure.rs`);
- **from source**: read in the dependency's source at the cited version, no test can hook it;
- **unverified**: neither: the row is not closed.

A row whose objects are all observed or from source, with every object erased, is `tested`; one
with a "from source" object says so in its note. Where a dependency frees key memory unerased, the
row stays open until it is fixed from the engine's side (a holder that overwrites the storage
after the value's drop), by the dependency's own erase-on-drop feature, or by a fork of the
dependency that overwrites before release (owner ruling, 2026-11-29: "You fork the library and
make this shit happen... NO OPEN MUSTS!"). CPU registers and signal frames are not storage a
program can erase and are outside such a clause by this ruling. The cited versions are re-checked
when a dependency's version changes: `scripts/check-provider-versions.py` (CI, job
`key_residue`) fails when a provider resolves to a version other than the one the evidence cites,
and `docs/releasing.md` ("Before") has the re-check.

## Contradictions

Where a specification contradicts itself or another specification (a `conflict` row, a
standing departure in `docs/conformance.md`, or a note that records an ambiguity), the default
and the row's wording follow the current draft work of the people who maintain it, not the
project's own reading (rule recorded 2026-11-27; it is step 1 of the order below): the W3C editor's draft with its merged pull requests, candidate
corrections and issue resolutions; the IETF working group's "bis" Internet-Draft and tracker;
the RFC's errata. A note cites it by correction number, PR, issue or draft version, with its
date ("Candidate Correction 37, w3c/webrtc-pc PR #2794, 2022-12-08"), and says so plainly when no
draft work exists. `docs/conformance/draft-work.md` is the register of these: each entry quotes
the clauses, the draft work and its date, and whether the default matches it. A row that moves
to or from `conflict`, or a new departure, gets an entry there. The register is re-checked before
each release (`docs/releasing.md`).

## Grounds for a default that is not the RFC text

This is the documentation's policy for justifying any default that is not the literal text of
the clause (a `setting` or `conflict` row, a standing departure in `docs/conformance.md`, a
behaviour profile row, a note that records an ambiguity). It does not change the verdicts
above. A note gives its ground from the first of these that applies, and cites it:

1. **The standards bodies' own current work**: a Verified erratum, a bis or successor document
   or Internet-Draft, a W3C candidate correction, a working-group decision on its tracker. Cite
   the number, its state and its date.
2. **What the deployed reference implementation does**: libwebrtc as shipped in Chrome (cite
   the source file and function, and the revision or date read; the behaviour profiles'
   evidence classes "observed" and "from source" say which), then Firefox and WebKit where they
   agree or differ.
3. **A recorded measurement in this repository**: the test, the run id and the figures, both
   forms.

A defect or self-contradiction in the RFC text, shown with the text quoted (and the arithmetic
or example), says why the literal form is not the default; it is stated together with whatever
of 1 to 3 applies. Where none of 1 to 3 supports a default, the note says so plainly: "This is
a choice of rtci's default profile; `StrictRfc` selects the RFC form and `Chrome` selects
libwebrtc's" (or that libwebrtc has no such behaviour). Who decided a default, and when, is
provenance ("recorded 2026-11-26"); it is written after the ground and is never the ground.

## Classes of the open MUST rows

Every MUST row that is `untested`, `partial`, `missing`, `violated`, `setting` or `conflict` has exactly one
class in `open-must.tsv`, with a size (S, M, L), an owner area and what would close it:

| Class | Meaning | Closes by |
|---|---|---|
| A | RFC behaviour implemented and tested, a named setting, not the default on a cited ground (standards-body work, libwebrtc as shipped in Chrome, a named browser cell or deployed peer that cannot interoperate, or a named repository test that measured it worse) | Verdict `setting` (the setting, the RFC-form test and the ground cited: the work, the source path and revision, the cell or peer with its error, or the measurement test with its numbers) |
| B | Implemented, lacking a test that fails without it | A test, checked by mutation |
| C | Partly implemented | The missing part, with tests |
| D | Not implemented | An implementation, with tests |
| E | Cannot be met or observed inside this engine for a stated reason (a crypto provider's interface, the application's or the operating system's responsibility, a clause that binds a different role, a specification that supersedes it for this kind of endpoint) | `n/a` with the reason when the clause does not bind the engine; otherwise a test of the engine-side guarantee, or it stays open as never testable, with the reason |
| F | The note is stale: the behaviour is already tested on this tree | The verdict, once the cited test is checked by mutation |
