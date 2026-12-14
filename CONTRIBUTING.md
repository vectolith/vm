# Contributing

## Requirements

- Rust, at the version pinned in `rust-toolchain.toml`
- `rustfmt` and `clippy` components
- Architecture-matched QEMU (`qemu-system-x86_64` or `qemu-system-aarch64`), `qemu-img`, and matching OVMF/AAVMF firmware for runtime work
- A usable `/dev/kvm` for guest boot tests; unit tests do not require KVM or QEMU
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
