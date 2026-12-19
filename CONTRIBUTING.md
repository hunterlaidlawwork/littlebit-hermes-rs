# Contributing to A LittleBit Of Hermes

## What this repo asks of you

Three things, in order: **run it before you change it**, **measure what you claim**, and
**say plainly what you did not measure**. The second one is enforced by CI; the third is
enforced by reviewers.

Retired material is moved to `attic/` (gitignored), never deleted outright, so the
last copy stays on the machine that removed it. `attic/README.md` records what moved
and why.

## Environment

Supported today: **Linux x86_64** with `bash`, GNU `make`, and **Python ≥ 3.10**.
Core (console, reflex gates, tests) needs **zero third-party packages** — if your change
adds an import that is not in the standard library, it belongs behind the optional
training stack, not in the path a fresh clone runs.

Optional, for a live chat server:

- `cmake`, `git`, and `glslc` (Vulkan shader compiler) — `make runtime`
- the GPU training stack — `pip install -r requirements-train.txt` into the venv
- a prebuilt `llama-server` from the latest release, if you would rather not build

Optional, for the application-menu entry:

- `scripts/install-desktop.sh` writes `~/.local/share/applications/littlebit-hermes.desktop`
  and copies the icon — no root, no desktop session needed to install
- `xdg-open` launches the console from the entry; `desktop-file-validate` checks it
  when it is on PATH (`tests/test_desktop_entry.py` installs into a fake
  `XDG_DATA_HOME` and validates only if the tool exists)

Two experimental platform builds exist, and both are labelled with exactly what has been
run, because neither has been run on the hardware its users actually own:

- **Windows** — two zips, both on the v0.1.3 release and both unsigned (SmartScreen
  warns). `packaging/windows/build-windows-zip.sh` builds the chat-only one: a
  LittleBit-patched `llama-server` (loads standard and LittleBit-format GGUFs) plus a
  chat page — no console, no gate; its server and launcher ran on a GitHub
  `windows-latest` runner (Windows Server) and the zip ran under **Wine 12** — no
  physical Windows machine yet. `packaging/windows/build-console-zip.sh` builds the
  console zip: embeddable CPython 3.12, `hub/ reflex/ packs/` and the same patched
  server — that one carries the gate and has been exercised under **Wine 12** only.
- **Android** — `android-app/` builds an arm64 APK without Gradle (`aapt2` → `javac` →
  `d8` → `zipalign` → `apksigner`). The debug keystore is `~/.android/debug.keystore`
  (override with `ANDROID_DEBUG_KEYSTORE`); rebuilding against a different keystore
  fails `adb install -r` with a signature mismatch. It ran on an **Android 13 x86_64
  emulator** and on a **Galaxy S25 Ultra (SM-S938W, Android 17, arm64-v8a)** from
  the release APK (see `docs/ANDROID.md`); the emulator cannot stand in for a phone
  (an arm64 AVD refuses to boot on an x86_64 host). The APK downloads the
  support-triage arm and its WebView carries one gate for that pack — one skill,
  no ledger, no console.

Never add a platform claim to the README or a doc until the hardware named in the claim
has run it — "emulator-tested" and "Wine-tested" are the whole of what may be said
until a phone or a Windows box says otherwise. See `docs/ANDROID.md` and
`docs/WINDOWS.md` for what each build is and is not.

## Getting set up

```bash
git clone https://github.com/Hermes-cli-rs/littlebit-hermes
cd littlebit-hermes
make setup      # checks Python, creates .venv, prints the preflight report
make test       # stdlib unittest, no GPU, no network, no weights
make doctor     # prints every piece of the stack as measured right now
make start      # Mission Control on :11437; boots with no model at all
```

`make model` fetches a SHA-256-verified GGUF and `make runtime` builds `llama-server`
(`~3 min` cold on a 24-core box; jobs are capped by RAM, `JOBS=4` is a safe override on 16 GB).
`./start.sh --check` exits non-zero while a binary or model is missing and prints the
command that fixes each gap.

## What CI checks, and what you should run first

```bash
make test                   # unittest discover over tests/ — every declared test must be collected
make packs                  # every packs/*.json must parse
python3 scripts/fold_wordcount.py --max 370
```

`make ci` runs all three plus `compileall` over the same seven directories `ci.yml`
compiles, so it is the one command to run before opening a pull request;
`tests/test_readme_claims.py` parses both files and fails if the two directory
lists differ.

Four of these are gates, not suggestions:

| Gate | What fails without it |
|---|---|
| `tests/` suite | a test class that is declared but never collected (the integrity test names it) |
| `scripts/fold_wordcount.py` | the README's "above the fold" count moving because someone moved a `---` |
| `scripts/bench/extract_benchmarks.py` | a published benchmark figure that no longer resolves to a captured run |
| `.github/workflows/ci.yml` | no third-party packages on a naked clone, `bash -n` on the entry points, console boots |

## The rule about numbers

**No number goes in `README.md` unless it came from a run.**

- Benchmark tables: every row maps to a session and message id in
  [`scripts/bench/README.md`](scripts/bench/README.md). Add the row to the ledger in
  the same change, and keep the raw tool line beside it.
- A throughput figure is only publishable if the completion that produced it is readable
  prose. `llama.cpp` reports a rate for whatever it generated, so a model looping on one
  token always scores fastest — those samples are `DEGENERATE` and the extractor rejects
  them. `python3 scripts/bench/extract_benchmarks.py --db <profile>/state.db` prints the
  classification with each sample.
- A figure from a different run may not be paired with another run's half. If a prefill
  came from run A and a decode from run B, that is two rows or no row.
- Withdrawn numbers stay in the ledger with the reason. Never edit a published tag to
  correct a sentence that is merely one commit behind; cut the next tag.

```bash
python3 scripts/bench/extract_benchmarks.py --db <profiles>/<profile>/state.db
python3 scripts/bench/extract_benchmarks.py --check-ledger --db <profiles>/<profile>/state.db
```

`--check-ledger` re-checks every message id the ledger cites; the database is opened
`mode=ro`, and without one the script prints `SKIPPED` and the ids it could not verify.

## Adding a Business Skill Pack

Self-contained JSON under `packs/`: an explicit `allowed_tools` allowlist, at least five
curated examples, and at least one `ABSTAIN:` boundary example showing a request that
must escalate. Packs are data — no code in a pack, and nothing destructive in a
read-only pack.

## Changing the safety gates

`reflex/router.py` is the part a mistake matters in. Any change must keep the abstention
behaviour for an untrained skill, a disallowed tool, a destructive command in a read-only
skill, and degenerate or low-confidence output. The reason strings there
(`muscle_memory_untrained`, `invalid_tool_schema`, `blocked_destructive_action`,
`lsp_verification_failed`, `degenerate_output`, `model_self_abstained`) are contracts:
`docs/ARCHITECTURE.md` quotes them, so rename one and update the doc in the same commit.

Keep plugins isolated: Hermes plugins must never modify Hermes Agent core files — they
integrate only through the documented `ctx.register_*` APIs and hooks.

Add a test for the direction you fixed **and** a negative control — a check that has
never been seen to fail is a guess.

## Never commit

Model weights, `evidence/`, `dist/` builds, `runtime_state.json`, Hermes datasets,
`state.db` files, or anything under `models/`. `.gitignore` covers them; if you find a
secret in a log you are quoting, scrub it before it reaches the repo.

## Proving a fix

- Run `make test` and paste the real count and time.
- If the fix is about exit codes or preflight, show both directions: the failing case
  and the passing case, from a clean `git archive` rather than your working tree.
- If the fix touches the console, fetch `http://127.0.0.1:11437/` and report the status
  and byte count — the console is stdlib Python, so it must serve before any model is
  downloaded.
- When a claim in a commit message is about the public repo, read it back with
  `Accept: application/vnd.github.raw` (or pin the sha256) — `raw.githubusercontent.com`
  can serve a cached copy and a stale read looks identical to a fresh one.

## Commits and pull requests

One change per commit, path-scoped in a shared checkout (`git add <file> && git commit
-- <file>`) so someone else's in-flight diff does not land under your message. Run
`git rev-list --count origin/main..HEAD` before you push; if it is more than your own
commits, stop and push your own work to a branch instead.

Commit messages say what was measured, not just what changed:

```
bench: drop unpublished 227 tok/s loop from fold, cite msg 1645, close sqlite handle
fix: start.sh --check exits 1 while a binary or model is missing
```

Security reports go through [SECURITY.md](SECURITY.md), not a public issue.


## Community contribution path — built by community, for community

**Built by community, for community.** Anyone can push a change: you do not need write access to
the repo. The path is always **fork → branch → pull request**.

```sh
# 1. fork on GitHub, clone your fork
git clone git@github.com:<you>/littlebit-hermes-rs.git && cd littlebit-hermes-rs
git remote add upstream https://github.com/Hermes-cli-rs/littlebit-hermes-rs.git
# 2. short-lived branch off main
git switch -c feat/my-change
# 3. commit with a DCO sign-off and a Conventional Commit subject
git commit -s -m "feat(scope): imperative summary"
# 4. push to your fork and open the PR
git push -u origin feat/my-change
gh pr create --repo Hermes-cli-rs/littlebit-hermes-rs --base main --fill
```

- **Branches:** `feat/<slug>`, `fix/<slug>`, `docs/<slug>`, `chore/<slug>`, `refactor/<slug>`,
  `test/<slug>`, `perf/<slug>`, `ci/<slug>`, `build/<slug>`. `main` is the only long-lived branch.
- **Commits:** Conventional Commits (`<type>(<scope>): <imperative summary>`) and a DCO sign-off
  (`git commit -s`, [developercertificate.org](https://developercertificate.org/)). No CLA form.
- **Gates:** the repo's `.github/workflows/ci.yml` is the source of truth; run it locally before
  pushing — `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked`, `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps`, plus `sh -n`
  on install scripts. A PR merges only with CI green.
- **Licence:** MIT OR Apache-2.0; contributions are accepted under the same dual licence.
- **Labels:** `good first issue` marks scoped starter work (file pointer + expected test);
  `build-request` feeds the community loop. See [docs/LABELS.md](docs/LABELS.md).
- **Community loop:** issues, feature requests and build requests go through
  `community-build scan` → `plan` (master brain) → `build` (branch, gates, PR) → `release`
  (next tagged version); see
  [community-build-rs](https://github.com/Hermes-cli-rs/community-build-rs) and the
  *Community loop* section of
  [HOW-IT-WORKS.md](https://github.com/Hermes-cli-rs/hermes-stack/blob/main/HOW-IT-WORKS.md).
- **After merge:** a release is tagged `vX.Y.Z` (matching `Cargo.toml`), the release workflow
  builds artifacts + `SHA256SUMS` and publishes the GitHub release automatically.
- **Conduct:** [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). **Security:** report privately, see
  [SECURITY.md](SECURITY.md).
