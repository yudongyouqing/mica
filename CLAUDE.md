# CLAUDE.md

Mica is a Windows-native terminal emulator written in Rust (`mica-core`, `mica-render`, `mica-app`).

## Commands

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p mica-core -p mica-render
```

## Git Workflow

- Conventional commits (`feat:`, `fix:`, `test:`, `docs:`, `chore:`).
- Branch from `dev`, open PR into `dev`; `main` accepts merges from `dev` only.
