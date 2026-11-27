---
name: upkeep
description: Maintenance run for nuntio - update every dependency (lockfile, held-back and coupled requirements, incompatible majors), keep rust-version at what the dependencies need, clear every cargo-deny finding by updating rather than ignoring, refresh the pinned GitHub Actions and CI tools (actions by SHA, zola, appimagetool, cargo-deny, cargo-about), re-check every "the version X already uses" comment in Cargo.toml, and land each step as its own gated commit pushed to origin main; a winit or alacritty_terminal migration, a new crate or license in the graph, and moves that touch the self-update's verification only after the user approves them.
---

# upkeep

Goal: nuntio runs on the newest dependencies and tools it can, carries no advisory, duplicate or stale pin longer than necessary, and every comment that explains a version in `Cargo.toml` is still true. A run ends with each constraint either lifted or re-confirmed with a current reason.

This skill is in English; messages to the user are in the language the user writes in (German).

`AGENTS.md` and `CONTRIBUTING.md` apply in full. Most relevant here:

- The gate of `AGENTS.md` ("Gate") passes before every commit; pushing follows "Finishing a change" (explicit paths, `git pull --rebase origin main`, push only to `origin`, a red `main` first).
- `deny.toml` gets no `ignore` and no new source or license from this run on its own: an advisory is fixed by updating (`cargo update -p <crate> --precise <version>`), anything else is the user's decision.
- `SPEC.md`, `TODO-engines.md`, `docs/proposals/` and regenerated `assets/icons/` are never committed.
- Never build in the Windows checkout `/mnt/c/Users/felix/code/nuntio`.
- A security problem found on the way is reported to the user in the chat, never written into a file of the repository.

## 1. Setup

- Target repository: `git rev-parse --show-toplevel` if `crates/nuntio-term/` exists there, otherwise `~/code/nuntio`.
- `git fetch -q origin`. Tracked changes in the checkout or a branch other than `main`: work in a worktree, `git worktree add ../nuntio-upkeep -b upkeep-<YYYY-MM-DD> origin/main` (append `-2`, `-3` if taken), and remove it at the end. Untracked planning files (`SPEC.md`, …) alone don't need one. Otherwise work on `main` in the checkout, up to date with `origin/main`.
- Baseline before touching anything: `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`. What fails here is pre-existing; it goes into the report and is not fixed or blamed inside an upkeep commit.

nuntio has no forks and no `[patch]` section; `deny.toml` allows no git source. A run that would need one (a fix only on a branch of winit, wgpu or alacritty_terminal) asks the user first.

## 2. Inventory (read-only)

Collect before changing anything:

- **Dependencies:** `cargo update --dry-run --verbose` lists the semver-compatible moves and, as `(available: …)`, newer incompatible versions (never `--workspace`: that flag moves only the members and reports nothing). The workspace uses resolver 3, which holds crates back that need a newer Rust than `rust-version`: run it a second time with `--ignore-rust-version` and note every crate that only moves there. For each requirement in `[workspace.dependencies]` and in `xtask/Cargo.toml` (`resvg`) note current, newest release and whether the step is compatible. crates.io answers what a release depends on and needs: `curl -sA nuntio-upkeep https://crates.io/api/v1/crates/<crate>/<version>` (`rust_version`) and `…/<version>/dependencies`.
- **Coupled requirements:** every comment in `Cargo.toml` that ties a crate to another one's choice (`The version rustls already uses` for `ring`, `the version alacritty_terminal uses` for `polling` and `base64`, `ahash` for `getrandom`, `wgpu and arboard` for the `objc2` crates, `wgpu` for `windows`): check with `cargo tree --workspace --all-features --target all -i <crate>@<version>` that the requirement still matches the version its user resolves to, and note those that drifted.
- **rust-version:** the comment names the dependency that needs the most (`sysinfo` today). The real maximum: `cargo metadata --format-version 1 | jq -r '.packages[] | select(.rust_version) | "\(.rust_version) \(.name) \(.version)"' | sort -V | tail`, and the newest stable (`rustup check`).
- **deny.toml:** `cargo deny --all-features check` for the current state (advisories, yanked crates, licenses, sources); `deny.toml` and `about.toml` (`accepted` mirrors `[licenses].allow`; an xtask test checks it).
- **CI pins** in `.github/workflows/{ci,pages,release}.yml`: every action pinned by SHA with its version comment (`actions/checkout`, `actions/upload-artifact`, `actions/download-artifact`, `actions/upload-pages-artifact`, `actions/deploy-pages`, `Swatinem/rust-cache`, `taiki-e/install-action`, `dtolnay/rust-toolchain` at `master`); `zola@<version>` (ci.yml and pages.yml); `APPIMAGETOOL_VERSION` and `APPIMAGETOOL_SHA256` (ci.yml and release.yml); the runner images (`ubuntu-22.04` in release.yml is the oldest supported one on purpose, for glibc).
- **Shipped notices and platform floors:** `assets/musl/COPYRIGHT` against the musl version the current Rust bundles for `x86_64-unknown-linux-musl` (the Rust release notes name it; `https://git.musl-libc.org/cgit/musl/plain/COPYRIGHT?h=v<version>`); `LSMinimumSystemVersion` in `assets/Info.plist` against the minimum macOS of Rust, winit and wgpu.
- **Earlier runs:** `git log --oneline -i -E --grep 'update|bump|upgrade|advisor|RUSTSEC' -30`: what was moved or declined recently and why.

## 3. Approval

After the inventory, one `ask` call with one checkbox per move that needs the user, each with changelog highlights, what breaks and an estimate of the work:

- A new winit minor (0.31): an event-loop migration of `app.rs` and the window code, not upkeep; also when wgpu or cosmic-text need it.
- A new `alacritty_terminal` minor: the core of `nuntio-term` (parser, grid, PTY); its changelog is read for changed escape-sequence behavior.
- `ureq`, `rustls`, `ring` or `webpki-roots` majors: the update check and the SHA-256 check of downloaded updates (`update.rs`, `update_install.rs`) depend on them.
- A crate new to the graph that is not a new version of an existing one, a license not yet in `deny.toml`, any change to `deny.toml` beyond removing stale entries.
- A `toml`/`toml_edit` major that could change how existing config files are read or written back.
- A runner image change (`ubuntu-22.04` retired by GitHub, …).

Declined moves stay as they are; a hold-back comment next to the requirement names the decision.

## 4. Changes

In this order, each its own commit:

1. **Lockfile:** `cargo update`. Compatible moves only, no `Cargo.toml` change. Advisories that `cargo deny` reported are fixed here; one whose fix needs an incompatible step goes to step 3.
2. **rust-version:** when crates only moved with `--ignore-rust-version`, raise `rust-version` to what they need (never above the current stable), update its comment to name the crate that needs the most, then `cargo update` again. CI checks it as MSRV on every OS. `rust-toolchain.toml` stays on `stable`.
3. **Incompatible majors**, one crate or one coupled group per commit (`wgpu` with `objc2*`, `windows` and `cosmic-text` when they must move together; `alacritty_terminal` with `polling` and `base64`; `rustls`/`ureq` with `ring`; `ratatui` with its `crossterm`). Read the crate's changelog for the whole range first; adapt the code with a clean cutover, no compatibility shims. Each coupled requirement and its comment moves with the crate it follows. A move that brings a second copy of a crate into the graph only to satisfy one requirement is not made; it becomes a hold-back with its comment.
4. **Coupled requirements that drifted:** moved to the version their user resolves to, comment kept true.
5. **CI pins:** each action to the SHA of its newest release tag (`gh api repos/<owner>/<repo>/commits/<tag> --jq .sha`), the version comment updated in every workflow in the same commit; `dtolnay/rust-toolchain` to the head of `master`. `zola` to the newest release when `cargo xtask site` still builds with it (check locally if `zola` is installed; otherwise the report says CI checks it). `appimagetool` to the newest release with its SHA-256 computed from the downloaded file, in both workflows.
6. **Notices and floors:** `assets/musl/COPYRIGHT` replaced if the bundled musl's differs; `LSMinimumSystemVersion` raised only if a dependency now requires it (ask first: it drops users).

A move that does not build cleanly within one commit is dropped (`git reset --hard HEAD`) and reported with the blocker, never landed half-way.

The vendored skills in `.omp/skills/` (impeccable) and the plugins in `.omp/plugins/` are not part of this run.

## 5. Per commit

- The full gate from `AGENTS.md`; `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` too when a major move touched public types.
- `cargo test -p xtask` after a change to `deny.toml` or `about.toml`.
- A move that touches rendering or input (`wgpu`, `winit`, `cosmic-text`, `fontdb`, `etagere`, `image`, `alacritty_terminal`, `arboard`, `ratatui`): checked headless with `cargo xtask drive` as in `AGENTS.md`: start, type into a shell (`ls --color\r`, a split, a new tab), `wait-idle`, `shot`, and look at the screenshot; text, colors, tab bar and status bar look as before. For `ratatui`, also both terminal apps: `type 'nuntio-config\r'` and the action `open_notes` (nuntio's panes have them on `PATH`). `drive stop` at the end.
- Platform-specific crates (`objc2*`, `windows*`, `windows-sys`, `starship-battery`, `sys-locale`): `cargo check --workspace --target <triple>` where the target is installed (`rustup target list --installed`); otherwise "to verify on macOS/Windows" in the report, naming what uses the crate (macOS menu bar, Metal layer color matching, DirectComposition, ConPTY).
- Commit per `CONTRIBUTING.md`: imperative subject, at most 72 characters (`Update dependencies`, `Update wgpu to 31`, `Update pulldown-cmark to 0.13.6 for RUSTSEC-2026-0433`); the body says what moved and why. Trailer: `Changelog: security` when the move fixes an advisory, `Changelog: changed` or `fixed` when users notice it, none for an internal move or a CI pin.

## 6. Land and report

- `git pull --rebase origin main`; new commits mean the gate again. Look once at the newest CI run of `main` (`gh run list --workflow ci.yml --branch main --limit 1`) as `AGENTS.md` says, then `git push origin HEAD:main`; rejected: rebase, gate, push. CI of the own push is not waited for.
- Remove the worktree and the local `upkeep-*` branch this run made; a worktree whose push failed stays and is named in the report.

Report in the chat: pushed commits (hash, subject); the advisories fixed; the hold-backs and coupled requirements still in place and what they wait for; rust-version before and after and the crate that sets it; the CI pins moved; moves asked and declined; what needs checking on macOS or Windows; whether a `Changelog: security` commit landed since the last tag, so a release may be due (the release flow is its own task); and security observations in their own section.
