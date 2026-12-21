# Agent notes

Vali is a Scheme (R7RS-small plus SRFIs and some R6RS names) built to be embedded in Rust hosts. It is a Cargo workspace of crates under `crates/`, pinned to stable Rust in `rust-toolchain.toml`, edition 2024.

## Commands

Tasks live in `mise.toml` and run through `bin/mise`, which downloads a pinned mise on first use (`bin/mise install` sets up the toolchain and cargo-deny). `mise.toml` holds only hk; the Rust toolchain and the other development tools are in the `development` environment, `mise.development.toml`, which `.miserc.toml` turns on by default. CI's commit-message check sets `MISE_ENV` empty to install hk alone.

`bin/cargo`, `bin/rustc`, `bin/rustfmt` and `bin/rustup` run those tools through mise, with the project's toolchain and environment, from any directory. An IDE that can't use mise itself can take `bin/` as its toolchain: in RustRover, set Settings → Rust → Toolchain location to the repository's `bin/` folder. RustRover keeps that in `.idea/workspace.xml`, which isn't shared, so each clone sets it once.

- `bin/mise run check`: everything CI runs (`lint`, `test`, `docs`, `deny`).
- `bin/mise run test`: every test, as four tasks run in turn, which CI runs side by side. `test-base` is `cargo test --workspace` and the library tests with `VALI_ROUND_TRIP=1`; `test-debugger` is the native debugger tests, with `--features native-frames`; `test-no-opt` runs the whole `it` binaries, the regressions and the conformance suites with `VALI_NO_OPT=1`, where a test that asserts on optimiser output skips itself; and `test-eager` runs the same three with `VALI_EAGER=1`, which converts every function of a library as it loads, where the default converts each as it is first called.
- `bin/mise run lint`: `cargo fmt --all --check` and Clippy with `-D warnings`.
- `bin/mise run docs`: rustdoc with `-D warnings`, so a broken intra-doc link fails the build.
- `bin/mise run bench`, `bin/mise run bench-compare OLD NEW`: the programs in `benchmarks/`. `bin/mise run vali-bench ARGS` runs vali-bench's other commands, such as `calibrate`, with the same build flags; `count NAME` needs the counters feature instead, as `mise.toml` says.
- One crate: `cargo test -q -p vali-opt`. One test file: `cargo test -q -p vali-compiler --test it libraries::` (vali-compiler's and vali-runtime's integration tests are modules of one `it` binary). One regression: `cargo test -p vali-test --test regressions NAME`.

`cargo test` builds with opt-level 1 (`[profile.test]` in `Cargo.toml`). Other builds stay unoptimised.

## Testing

The full suite (`bin/mise run test`, or `check`) takes a minute or two and loads every core, so keep it out of the edit-test loop.

- While working, run only the tests your change affects: `jouet test --affected`, or `cargo test -q -p <crate>`.
- Run the full suite once, just before you push or open a PR, or when the user asks for it.
- After a rebase that applied cleanly, re-run the affected tests and leave the full run to CI (`.github/workflows/check.yml`).

Scheme tests are `.scm` files that assert with SRFI 64 and start with `;;; key: value` header lines (`kind:`, `expect: fail`, …). `crates/vali-test/src/lib.rs` documents the header lines and the test kinds. A `scheme` test runs under every memory strategy. A test marked `expect: fail` fails the build once it starts passing, so take the marker off when you fix one. `tests/regressions/` holds one file per row of the requirements list.

## How code flows

Source goes through these stages:

1. `vali-syntax` reads it: lexer, event parser, spans, scope sets and syntax objects.
2. The expander in `vali-compiler` lowers it to the IR, whose types live in `vali-dist`.
3. `vali-opt` optimises the IR for each library.
4. `vali-bytecode` converts it to run-format bytecode and validates it, a library's functions each on its first call.
5. The VM in `vali-runtime` runs it.

Two formats, two policies:
- **The distribution format (`vali-dist`) is stable and versioned.** It is what compiled libraries ship as.
- **Run-format bytecode (`vali-bytecode`) is private and never shipped.** It is produced at load time, so conversion can do the validation and safety checks the runtime would otherwise repeat.

Until 0.0.1 is released, change either format, and the IR, whenever a design calls for it, and don't bump `FORMAT_VERSION` in `vali-dist` or `vali-bytecode`. Leave format version bumps out of ADRs too. Stale artifacts are caught by their build stamp and source fingerprint, not the version.

The standard libraries' Scheme sources are in `crates/vali-compiler/lib/` (`scheme/`, `srfi/`, `vali/`). `vali-stdlib`'s build script compiles them ahead of time and embeds the artifacts, so editing a library rebuilds `vali-stdlib` and everything that depends on it. `VALI_NO_PREBUILT=1` makes the `vali` CLI compile the libraries from source instead. `VALI_NO_OPT=1` turns off the optimiser, `VALI_ROUND_TRIP=1` round-trips artifacts through their encoding, and `VALI_EAGER=1` (or `vali_compiler::set_eager_conversion`) converts a library's functions to run-format bytecode as it loads, not on each one's first call. The `vali` CLI also caches the libraries it compiles from source in your user cache directory (ADR 0001 #10): `--no-cache` skips it, `VALI_CACHE_DIR` moves it, `VALI_CACHE_TRACE=1` prints what was loaded or compiled, and `vali cache clean` empties it. Tests that run the CLI must set `VALI_CACHE_DIR`.

## Docs and decisions

- `docs/architecture.md`: the crate map and the reason each boundary exists, the Rust and Scheme namespaces, and the toolchain policy. Some crates in its table (`vali`, `vali-artifact`, `vali-codegen`, `vali-build`, `vali-ide`) are planned and don't exist yet.
- `docs/adr/`: one record per design decision, indexed in `docs/adr/README.md`, which also states how records change. Read the relevant ADR before changing a design. New records start from `docs/adr/template.md`.
- `docs/bytecode.md`: the run-format instruction set.

## Commits and review

Changes are reviewed on GerritHub (`ssh://gerrithub.io:29418/go-valkyrie/vali-scheme`), which replicates to GitHub. One change is one commit: push it with `git push gerrit HEAD:refs/for/main`, and answer review by amending the commit and pushing again, not by adding commits.

Commit messages are Conventional Commits, and `hk.pkl` checks them:

- **Subject:** `type(scope): description`, where `type` is one of `build`, `chore`, `ci`, `docs`, `feat`, `fix`, `perf`, `refactor`, `revert`, `security`, `style` or `test`. `scope` is optional and must be one of the scopes listed in `hk.pkl`: the crate without its `vali-` prefix, or `adr`, `bench`, `debugger`, `fuzz` or `mise`. Add a scope there when a new crate or area appears. Start the description lower-case (acronyms such as ADR or IR are fine), and don't end it with a full stop.
- **Body:** wrap at 72 characters. URLs, indented or fenced code, and trailers may run longer.
- **Trailers:** `Fixes: #N` for each GitHub issue the change resolves, so the issue closes when the commit reaches `main` on GitHub; `Co-Authored-By`; and the `Change-Id` the hook adds. No others.

Install the hooks once per machine with `hk install --global --mise` (Git 2.54 or later), or `hk install --mise` in this clone. They run rustfmt before a commit, then check the message and add the `Change-Id` Gerrit needs.

## CI

Changes under review are checked by `.github/workflows/gerrit-verify.yml`. The gerrithub-ci Worker (https://github.com/go-valkyrie/gerrithub-ci) starts it for each new patch set from a trusted uploader, and for anyone else's once a trusted reviewer comments `recheck`. It runs the checks (`checks.yml`) and hk's commit-message checks on the patch set, then votes `Verified` on the change. A patch set that only touches files the checks never read gets only the commit-message checks. CI doesn't review changes; `.claude/workflows/vali-review.js` is a review to run by hand in Claude Code, and builds its answer with the `gerrit-review` skill, whose `post.sh` posts a finished answer to Gerrit when asked to. Run a review from an up-to-date checkout of main: the skill's scripts refuse a checkout whose `.claude`, AGENTS.md, CLAUDE.md or ADRs differ from main's tip, so a change is never reviewed by its own rules. After editing the skill's scripts, run their tests with `bin/mise run test-review` (it needs jq and git); CI doesn't run them.

`.github/workflows/checks.yml` holds the checks both workflows run, as parallel jobs: lint, each part of the tests, the debugger tests, and docs and deny. It skips a commit that only touches files no check reads (`docs/`, `*.md`, `.claude/`, `.jouet/`, `fuzz/`, and `gerrit-verify.yml`), and its changes job holds that list. `.github/workflows/check.yml` runs it, and the benchmarks, on PRs and pushes to `main`, saving the Rust caches and the mise tools cache that patch sets restore. CI runs mise through `jdx/mise-action` at `bin/mise`'s version. `fuzz/` is a workspace of its own that needs nightly, and `fuzz.yml` runs it on a schedule.
