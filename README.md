# TestSweeper

TestSweeper looks at a Rust test suite you already have and tells you which smaller subset of tests to run when you don't have time (or CI budget) for the whole thing. It runs a baseline pass of your suite, then re-runs each eligible test individually under LLVM coverage instrumentation to measure exactly what code it exercises and how long it takes, and computes evidence-backed "portfolios" — smaller groups of tests — that still exercise as much of that measured code as possible.

**TestSweeper never deletes, edits, or generates tests.** It only recommends *which of your existing tests to run* for a given time/confidence trade-off. Its recommendations describe one measured run of your suite — they are not a guarantee that a smaller portfolio catches every bug the full suite would. See [Safety notes](#safety-notes--please-read-before-acting-on-a-recommendation) before you act on one.

## What you get

Run `testsweeper analyze` once against your workspace and it produces:

- **Exact** — a portfolio verified, by a fresh re-run, to cover everything the full suite covered. (It's a good, greedily-chosen portfolio, not a proof of the smallest possible one.)
- **p99 / p95 / p90** — smaller, cheaper portfolios that target 99%, 95%, and 90% coverage confidence instead of 100%.
- A **terminal summary** you can read immediately after analysis finishes.
- A **self-contained HTML report** you can open in a browser — no server, no network calls.
- A **JSON artifact** with the full evidence, for other tooling or CI to consume.

## Key ideas in one minute

| Term | Meaning |
|---|---|
| **Campaign** | One measured run of your suite: which tests ran, what code they covered, how long they took. |
| **Coverage** | The lines/branches of your code that were actually executed while a test ran, measured with LLVM instrumentation. |
| **Portfolio** | A named subset of your tests, chosen because it's cheap to run but still covers a target amount of what the full suite covers. |
| **Exact** | The portfolio verified to cover *everything* observed in the campaign — the safest recommendation TestSweeper makes. |
| **Confidence (p99/p95/p90)** | Portfolios sized to cover 99%/95%/90% of what the full suite covered, trading completeness for speed. |
| **Certified / verified** | A campaign whose Exact portfolio was re-run under fresh coverage and confirmed to still match the original measurement. Only a certified campaign is trustworthy enough to stand in for the full suite. |

## Requirements

TestSweeper V1 runs on Linux and macOS. The default path uses stable Rust with LLVM region coverage. Install:

- the stable Rust toolchain;
- the stable toolchain's `llvm-tools-preview` component;
- `cargo-nextest` (with `--tool-config-file` support); and
- `cargo-llvm-cov` (with `show-env --sh` support).

```bash
rustup component add llvm-tools-preview
cargo install cargo-nextest --locked
cargo install cargo-llvm-cov --locked
```

Branch coverage (in addition to region coverage) is optional, upstream-dependent, and needs a nightly toolchain — see [Stable regions and nightly branches](#stable-regions-and-nightly-branches) below.

## Quick start

From the root of the workspace you want to analyze:

```bash
cargo install --path /path/to/this/repo   # once, to install the testsweeper binary
testsweeper doctor                        # confirm your environment is ready
testsweeper analyze -- --workspace --all-features
testsweeper run exact                     # run the recommended smaller suite
```

`analyze` is the expensive step: it runs a baseline pass of your full suite, then re-runs each eligible test individually under coverage instrumentation, then re-verifies the Exact portfolio under fresh coverage. That's substantially slower than a normal test run and scales with how many tests you have — expect it to take several times longer than one full-suite run, not a fixed multiple. Results are cached under `target/testsweeper/`, so later commands (`report`, `run`) are fast, and an interrupted `analyze` resumes instead of starting over.

## Everyday commands

### `testsweeper doctor`

Checks that your environment has everything TestSweeper needs — OS, Rust toolchain, LLVM tools, Nextest, cargo-llvm-cov — before you spend time on an analysis. Run it first; a nonzero exit tells you what to install or fix.

To also check the optional nightly branch-coverage path:

```bash
rustup toolchain install nightly --component llvm-tools-preview
RUSTUP_TOOLCHAIN=nightly testsweeper doctor --branch
```

### `testsweeper analyze`

Measures your suite and produces the portfolios described above:

```bash
testsweeper analyze --manifest-path Cargo.toml -- --workspace --all-features
```

Anything after `--` is passed straight through to Cargo/Nextest for test selection (features, workspace scope, and so on) and becomes part of what identifies this specific campaign. Useful flags:

- `--include` / `--exclude` (before the final `--`) restrict which *source files'* coverage counts, using globs relative to each workspace package (for example, `--include 'src/**'`). These filter measured coverage, not which tests run.
- `--refresh` starts a brand-new campaign even if a matching completed one already exists.
- `--branch` also measures LLVM branch coverage, in addition to regions (requires the nightly toolchain — see below).

Analysis excludes ignored tests by default (while honoring an explicit Nextest ignored-test selection passed through the trailing Cargo/Nextest arguments) and excludes test-only source (`tests/`, `benches/`, `examples/`, generated `target/` files, and inline `#[cfg(test)]` code). It requires a clean passing baseline run first, and finishes by re-running the Exact portfolio under fresh coverage to verify it before certifying the campaign.

### `testsweeper mutate`

Adds mutation testing as a tie-break signal, on top of an already-`Complete` campaign:

```bash
testsweeper analyze -- --workspace   # must run first and complete
testsweeper mutate
testsweeper report                   # now shows mutation quality
```

Coverage alone often can't distinguish between tests that exercise the same lines — `mutate` breaks those ties. It generates mutants (via `cargo-mutants`) scoped to the code covered only by the "ambiguous middle": tests that are neither *mandatory* (the sole test covering something) nor *dominated* (their coverage is a strict subset of another test's), since those two groups are already decided regardless of mutation data. Each mutant is applied once, built once, and then tested against every candidate test in an isolated scratch copy of your workspace — your real source tree is never touched. The resulting per-test mutant-kill rate feeds back into the optimizer as a tie-break inside Exact's greedy selection, so among tests that cover identical code, `mutate` prefers the one that also catches more injected faults.

Like `report`, `mutate` defaults to the latest campaign (`--campaign <id>` picks another) and is a separate, explicitly-invoked step — `analyze` never runs it automatically, and it collects no coverage of its own. It's resumable the same way `analyze` is: a `mutate` run that already has stored mutants for the campaign reuses that mutant set and skips (mutant, test) pairs it has already scored, instead of starting over.

Useful flags:

- `--mutants-budget <n>` (default 300) caps how many mutants get generated and tested, so cost stays bounded on a large ambiguous middle.
- `--include-mandatory` also scores mandatory tests, for visibility — they're still selected unconditionally by the optimizer regardless of score, so this changes what gets *reported*, never what gets *selected*. Because a resumed run reuses whichever mutant set the campaign already has instead of re-listing, turning this on for a campaign you've already mutated has no effect until you also pass `--refresh`.
- `--refresh` discards any stored mutants and results for the campaign and starts over.

Two things worth knowing before you rely on it:

- Mutation quality is a tie-break among coverage-equivalent tests, not a general code-quality score — it never changes *what* a portfolio covers, only which of several equally-covering tests gets picked.
- `mutate` can change which tests make up the Exact portfolio (mutation quality shifted a tie). When it does, the previous Exact certification is dropped rather than carried forward, because that new selection was never actually run and verified together — `mutate` doesn't collect coverage, so it can't verify it either. `report` then shows Exact as unverified, `portfolio-exact.json` is withdrawn, and `testsweeper run exact` refuses until a fresh `analyze` re-validates the new selection. If mutation quality *doesn't* change the selection, the existing certification is preserved.
- The scratch copy `mutate` builds and tests mutants in lives outside your workspace, at a stable path under your system's temp directory (derived from your workspace path, so it's the same path every time). It's deliberately never cleaned up automatically and is reused across `mutate` runs — like a `target/` directory, keeping it warm avoids paying a full rebuild on every invocation.

### `testsweeper report`

Re-renders the terminal summary, HTML report, and portfolio files from what's already stored — no tests are re-run:

```bash
testsweeper report
testsweeper report --campaign <campaign-id>
```

Handy if a report failed to render the first time, or you want to reopen a past campaign. It can't turn an incomplete or unverified campaign into a verified one — that only happens by re-running `analyze`.

### `testsweeper run <portfolio>`

Runs one of the generated portfolios through Nextest, instead of your full suite:

```bash
testsweeper run exact
testsweeper run p99
testsweeper run p95
testsweeper run p90
```

Before running, TestSweeper re-checks that your workspace hasn't changed since the portfolio was generated (same source, same Cargo arguments, same tool versions). If it has, `run` refuses and asks you to re-analyze — or pass `--allow-stale` if you're confident the old evidence is still close enough for your purposes.

By default, `run` also includes any test that's new since the last `analyze` — Nextest discovers it live, so a test you just wrote doesn't silently go unrun just because you haven't re-analyzed yet. This only adds genuinely new tests; portfolio selection itself (what's deliberately excluded from p95, etc.) is unchanged. Since writing a new test changes your source, the staleness check above still applies — you'll typically need `--allow-stale` too. Pass `--known-only` to turn this off and run exactly the analyzed portfolio, nothing more (useful in CI, where you want to reproduce precisely what `analyze` verified).

## What TestSweeper writes to disk

Everything lives under `target/testsweeper/` in the workspace you ran `analyze` from:

| File | What it's for |
|---|---|
| `artifact.json` | The complete, versioned record of the campaign — the source of truth other tooling should read. |
| `portfolio-exact.json`, `portfolio-p99.json`, `portfolio-p95.json`, `portfolio-p90.json` | Portable manifests `testsweeper run` executes; each is tied to the campaign's fingerprint. |
| `index.html` | The offline, self-contained report — open it directly in a browser (`file://`), no server needed. |
| `cache.sqlite` | Resumable campaign state: observations, fingerprints, and diagnostics. |

The HTML report is a summary — it deliberately leaves out your source code, full captured test output, and the raw coverage matrix. `artifact.json` is the complete record if you need more detail.

## Safety notes — please read before acting on a recommendation

- TestSweeper **never deletes or rewrites tests**. It only recommends which of your *existing* tests to run.
- A recommendation is evidence about *one measured campaign*, not a permanent guarantee. If your code or tests change, re-analyze.
- Preserving 100% of *observed coverage* (the Exact portfolio) is not the same as preserving every possible bug-catching behavior — it doesn't account for assertions, data flow, timing, or code paths the campaign never exercised.
- Only a **certified** campaign (Exact re-verified under fresh coverage) is safe to treat as a full-suite replacement. If a campaign is incomplete — a baseline failure, an interrupted run, a flaky or timed-out test, invalid coverage, or a failed Exact re-verification — TestSweeper records that honestly instead of presenting an unsafe recommendation.
- Before trimming CI down to a smaller portfolio, also weigh things TestSweeper can't measure: test intent, platform-specific behavior, flakiness history, and any compliance or organizational requirements to run the full suite.

## What's not in V1 (and what might come later)

TestSweeper V1's core analysis measures coverage and runtime only. It does not import historical CI failures, select tests from a code diff, or support Windows, doctests, benchmarks, or non-`libtest` runners.

Mutation testing — sampling mutant-kill results as an additional signal — is available as the separate, opt-in `testsweeper mutate` step described above, but it's deliberately narrow: a tie-break among coverage-equivalent tests inside Exact's greedy selection, not a general fault-detection evaluation of every portfolio or a code-quality score. Historical CI failure import, changed-code test selection, and additional language collectors remain candidate follow-ons, each its own design and implementation effort built on top of V1's observation model.

## Reference

### Stable regions and nightly branches

Stable region coverage is the supported V1 path and the required Linux/macOS CI lane. Optional nightly mode treats regions and branch outcomes as separate coverage types, and each confidence target must satisfy both independently.

Nightly branch support can change with Rust and cargo-llvm-cov. The CI branch lane is intentionally `continue-on-error`; a failure there does not weaken the stable region-coverage gates or certify a branch campaign.

### Cache and resume semantics

A campaign fingerprint covers source and configuration inputs, Cargo selection arguments, environment and build target, coverage mode, and detected tool versions. An interrupted campaign resumes at test granularity only when that fingerprint is unchanged — completed valid observations are not rerun.

Any relevant change creates or requires a new campaign. Coverage bitmaps and element IDs never cross campaign fingerprints, and CI does not cache TestSweeper coverage campaigns across revisions. `--refresh` explicitly starts fresh even when a reusable completed campaign exists.

## For contributors

The release-readiness suite is:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --release --test scale optimizer_meets_v1_scale_budget -- --ignored --exact
npm ci
npx playwright install chromium
npx playwright test
TESTSWEEPER_E2E=1 cargo test --test e2e analyzes_fixture_workspace_and_certifies_exact_without_ignored_tests -- --ignored --exact
TESTSWEEPER_E2E=1 cargo test --test mutate mutate_scores_and_reorders_the_ambiguous_middle -- --ignored --exact
```

The ignored release test enforces a 30-second/1-GiB optimizer budget for a deterministic 10,000-test, 250,000-element, one-percent-density matrix. The browser suite uses a 10,000-test report fixture and enforces a 25-MiB file budget plus a two-second first interaction from navigation start. The `TESTSWEEPER_E2E` tests exercise the real toolchain (`cargo-nextest`, `cargo-llvm-cov`, and, for the `mutate` test, `cargo-mutants`) against a fixture workspace rather than mocks.
