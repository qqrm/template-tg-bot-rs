# Repository Agent Instructions

## Core Principles
- Keep automation simple and deterministic.
- Favor standard crates and clear error handling.
- Treat schedules as production jobs and monitor failures.

## Validation Loop
- `cargo fmt --all -- --check`
- `cargo check --locked --tests --benches`
- `cargo clippy --locked --all-targets --all-features -- -D warnings`
- `cargo nextest run --locked --all-features`

## Workflow Rules
- Never bypass failing checks on `main`.
- Keep secrets only in GitHub Actions secrets.

## Test Design and Evidence
- The default build stays a credential-free placeholder; its successful run is
  a scaffold smoke check. The optional `state` module (`src/state_store.rs`)
  ships behavioral tests on a scripted fake transport: request shapes,
  response parsing, and conflict retry logic. Any behavioral addition keeps
  real tests selected in CI: zero selected tests must fail the required test
  job.
- Start from observable contracts: request/response handling, message contents,
  duplicate delivery, retry limits, and persisted state. Derive expected results
  independently of the production implementation and test the real entry points.
- Use injected clocks and local/fake transports for deterministic failure cases.
  Exercise the production request builder, response parser, and retry/state logic;
  a mock that returns the final expected answer does not test those components.
  Never send Telegram messages or use production credentials from tests.
- For a behavior change, cover the relevant success and failure cases. Consider
  `proptest` for parsers, normalization, deduplication, and state transitions when
  an invariant spans many inputs. Generate meaningful valid/invalid classes,
  preserve minimized failures, and record seed/replay data.
- When strengthening tests or changing critical behavior, run a clean baseline,
  inject a plausible production defect in an isolated copy, run the same tests,
  restore the code, and rerun. Check the intended assertion, not just a nonzero
  process exit. Prefer a reviewer-selected defect when auditing test quality.
- Use targeted `cargo-mutants` where it can expose weak assertions. Report raw
  outcomes, scope, survivors, and equivalence justifications. Keep compilation
  errors, timeouts, crashes, and unrelated failures separate from assertion kills.
  Do not exclude a difficult case just to obtain a green report.
- Report the revision, commands, versions, selected tests/features, counts, and
  limitations. Builds, skipped jobs, missing tools, and zero tests are not passing
  behavioral validation. Avoid artificial tests for documentation-only changes.

## Rust Bot Tool Selection
- Keep normal tests fast and credential-free. Include doctests with
  `cargo test --locked --doc` if the project adds executable library examples;
  nextest does not execute them. Validate supported targets and feature sets.
- Add `cargo-fuzz` for complex/untrusted parsing if ordinary/property tests leave
  a useful search space; save the corpus and failures and set a finite time budget.
- Use Miri for applicable unsafe Rust and native sanitizers plus real ABI tests
  for foreign code. Use Loom only for synchronization modeled with its primitives.
- Consider Kani only for small critical functions with a precise contract. Record
  assumptions, reachable cases, and bounds; check that the proof is not vacuous.
- These advanced tools are not installed or required by the scaffold. Enable a
  tool only with a compatible pinned setup, reproducible command, meaningful
  detection control, and clear CI cost/trigger. Required checks must expose missing
  execution as failure; optional checks must report skips explicitly.

References: [Proptest](https://proptest-rs.github.io/proptest/intro.html),
[cargo-mutants outcomes](https://mutants.rs/using-results.html),
[Rust Fuzz Book](https://rust-fuzz.github.io/book/cargo-fuzz.html),
[Miri](https://github.com/rust-lang/miri), [Loom](https://github.com/tokio-rs/loom),
[Kani results](https://model-checking.github.io/kani/verification-results.html).

## State Persistence via Git (Optional `state` Feature)

Persist bot runtime state in Git itself: a dedicated state branch is the small
filesystem/database. No external state storage by default.

The mechanism is implemented: the optional `state` cargo feature (off by
default, so the default build stays credential-free and dependency-light)
enables the `state_store` module (`src/state_store.rs`). It reads,
checkpoints, and compare-and-swap updates one JSON document on the state
branch through the GitHub Contents API, re-reads and re-applies within a
bounded retry budget when concurrent checkpoints collide (409), and provides
`ensure_branch` for (re)provisioning from `{"version": 1}`. A workflow that
writes state must run with `permissions: contents: write` and pass
`GITHUB_TOKEN` to the process; the module reads configuration from
`GITHUB_REPOSITORY`, `GITHUB_TOKEN`, and optional `STATE_BRANCH`/`STATE_PATH`.

- Keep runtime state on a dedicated long-lived `delivery-state` branch,
  separated from code. State files are JSON at stable paths (single-file state
  such as `state.json`; larger or archived payloads under `data/`). Never store
  code there.
- Writes are performed by GitHub Actions only: each run reads the branch head,
  applies its changes, and appends one checkpoint commit with a stable message
  (for example, `Checkpoint delivery progress`) using the GitHub Contents API
  or a normal `git commit` on the state branch. Append commits only; never
  rewrite the state branch history. On divergence, re-read the head, re-apply,
  and commit again.
- Commit history of the state branch is the delivery/run audit log.
- Never merge the state branch into `main` and never merge `main` into it; the
  histories are unrelated by design. Delete the branch only for a deliberate
  state reset, then re-provision it with an initial empty state commit (for
  example, `{"version": 1}`).
- Keep `delivery-state` unprotected. The baseline protection on `main` (force
  pushes and deletion blocked, admins included) must never be extended to state
  branches: required checks would block bot checkpoint pushes and break
  delivery.
