# Mutation testing

A test that passes says nothing until it is known to fail when the behaviour it is cited for
breaks. Two kinds of evidence show that, and the clause audit records both
([RULES.md](conformance/audit/RULES.md), under Verdicts):

- **A mutation branch**: one deliberate change to the code a row names, on a `mut/<branch>`
  branch (one change per commit, each commit's tree the base plus that change alone), run with
  `agent-test.yml` and `expect: fail`, or many at once with `scripts/dev/run-at-commits.sh`.
  The row's test must be the one that fails.
- **A cargo-mutants run**: `.github/workflows/mutants.yml` lets
  [cargo-mutants](https://mutants.rs/) (MIT) make every mutant it can of one crate's code and
  runs the crate's tests against each. Its configuration is `.cargo/mutants.toml`.

## Starting a run

Dispatch `mutants.yml` (workflow_dispatch only; no schedule) on the ref to measure:

| Input | Meaning |
|---|---|
| `package` | The workspace crate whose code is mutated and whose tests judge it, e.g. `rtci-stun` |
| `file` | Optional glob: only files matching it are mutated (`cargo mutants --file`). Without a slash it matches the file name; with one, the path from the repository root, e.g. `rtci-stun/src/message.rs` |
| `timeout` | Optional: seconds one mutant's tests may run before it counts as a timeout. Empty: cargo-mutants sets it from the unmutated baseline's test time |

It runs on a GitHub-hosted `ubuntu-latest` runner, as the other dispatch-only workflows
(`agent-test.yml`, `capacity-compare.yml`) do, so that a run of hours never holds a slot on the
self-hosted pools. A whole crate can have thousands of mutants: start with `file` on the code a
row names, and keep whole-crate runs for the small crates. The run stops itself after 300
minutes and keeps what it measured (a warning says the outcomes are partial).

Through the ci tools, for example:

    ref: conf/some-branch   workflow: mutants.yml   inputs: package=rtci-stun file=rtci-stun/src/message.rs

Locally (on a machine allowed to run tests): `cargo install cargo-mutants --version 27.1.0
--locked`, then `cargo mutants -p rtci-stun -f rtci-stun/src/message.rs`.

## Reading the result

The run is a measurement. It is green when cargo-mutants measured, missed mutants and
timeouts included; it is red only when the tool failed: an input that is no workspace crate,
a crate whose tests fail unmutated (cargo-mutants exit 4: no mutant can be judged), an
internal error, or no outcomes written.

The run's summary (`scripts/mutants-summary.py` over `mutants.out/outcomes.json`) gives:

- **caught**: a test failed with the mutant in place. Good.
- **missed**: every test passed with the mutant in place: the change it made is not checked
  by any test of the crate. This is what the run is for.
- **timeout**: the tests ran past the timeout (often a mutant that makes a loop endless). Not
  evidence either way; rerun the file with a larger `timeout` if it matters.
- **unviable**: the mutant does not compile (a replacement value the type cannot take). Not
  evidence either way.
- a table per source file (most missed first) and the list of missed mutants, each named as
  cargo-mutants names it (file, line and column, then the change, for example `replace << with
  >> in MessageType::value`).

The artifact `mutants-<package>` holds the summary, `outcomes.json`, `mutants.json`,
`caught.txt` / `missed.txt` / `timeout.txt` / `unviable.txt`, the diff of every mutant and the
run's log.

What is left out on purpose (`.cargo/mutants.toml`): test files, test vectors and recordings,
fuzz harnesses, benches, examples and scripts, and `Debug` / `Display` implementations.
`#[test]` functions and `#[cfg(test)]` items are never mutated.

## Taking survivors into the audit

Each missed mutant is triaged against the audit tables (`docs/conformance/audit/*.md`, the
Code column names where each row's behaviour lives):

1. **In code a MUST (or SHOULD) row names, in the behaviour the row is about**: the row's test
   is weak: the behaviour can break and the cited test still passes. Strengthen the test (or
   write the missing one) so that it fails with that mutant, and make the mutant a mutation
   branch that proves it. Until then the row is not `tested` under RULES.md ("a test that would
   fail if the behaviour broke"): re-judge it (`untested`, with the mutant named in the Note),
   rather than leave a verdict the run has contradicted.
2. **In code a row names, outside the behaviour of any row** (logging, a statistic no row is
   about, a cheaper path to the same result): no audit change. If it hides a real gap, open the
   test there anyway.
3. **An equivalent mutant**: the change does not alter behaviour (a `>=` that can never meet
   equality, a default the next line overwrites). Note it in the run's triage so the next run
   does not redo the work; nothing to fix.
4. **A defect found**: the mutant shows the code is wrong rather than untested (the mutated
   form is the one the specification asks for). Fix it in its own commit with a failing test
   first, as any behaviour change.

A row given or kept `tested` on the strength of a run cites it in its Note: `mutation:
mutants.yml run <id> (<file>: 0 missed in <function>)`, or the mutation branch and its run.
