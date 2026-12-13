# Feature 004 Baseline

- Recorded at: `2026-12-11T03:07:04Z`
- Host: Linux `aarch64` (OmO workspace; task plan names `lizhan-spark` as the reference host)
- Revision: `2fdacaeb5473fcfdfd76b1de92dbaf6bc2cf9e77`
- Rust: `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- Cargo: `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- `rust-toolchain.toml` pins channel `1.100.0`.

## Locked baseline

| Command | Result |
|---|---|
| `cargo +1.100.0 build --workspace --locked` | PASS; dev profile finished in 0.35 s |
| `cargo +1.100.0 test --workspace --locked` | PASS; all executed unit, integration, and doc tests passed; 4 live-network tests were ignored by their existing annotations |
| `scripts/check-boundaries.sh` | PASS; dependency boundaries are valid |
| `scripts/check-boundaries.sh --self-test` | PASS; 21 forbidden boundary injections detected |

No pre-existing failures were observed in these baseline commands. The workspace had pre-existing user changes at baseline; see the session's starting `git status` and do not treat those files as feature-owned changes.

## Ignore-file check

The repository is a Git worktree. `.gitignore` already covers Cargo output (`target`, debug, and release artifacts), shared temporary/editor artifacts, and Python bytecode. No Dockerfile, Node/ESLint/Prettier, Terraform, or Helm setup was detected, so no corresponding ignore files apply.
