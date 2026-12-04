# Contributing

## Requirements

- Rust, at the version pinned in `rust-toolchain.toml`
- `rustfmt` and `clippy` components
- `qemu-system-x86_64` and `qemu-img` for runtime and storage work
- `shellcheck` for the dev box script

## Before opening a pull request

Run exactly what CI runs:

```
cargo build --workspace --locked
cargo test --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
bash -n ubuntu-tcg-devbox.sh
shellcheck -S warning ubuntu-tcg-devbox.sh
```

## Ground rules

- No behaviour is assumed. If a path, symbol or command was not read or run,
  say so in the pull request instead of implying it was verified.
- Keep schema changes additive and bump `SCHEMA_VERSION` with a migration.
- State transitions must stay validated by the state machine in `vm-core`.
