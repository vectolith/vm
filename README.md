# VECTOLITH VM

VECTOLITH VM is an independently managed virtualization engine for Linux hosts.
The initial execution backend is KVM/QEMU. VECTOLITH owns VM configuration,
validation, lifecycle orchestration, and management interfaces rather than
delegating its product architecture to libvirt.

## Initial scope

- Linux x86_64 host with KVM available through `/dev/kvm`
- QEMU as the initial virtual-machine monitor
- QMP over a Unix-domain socket for machine control
- Declarative TOML VM configuration
- Rust workspace and native `vectolith-vm` CLI
- Linux guests first; Windows guest compatibility is a planned target

macOS guests are not supported by the generic Linux-host backend. Any future
macOS capability must be separately designed for compliant Apple-branded
hardware and applicable Apple licensing terms.

## Requirements

- Linux x86_64
- Rust stable toolchain
- `qemu-system-x86_64`
- KVM enabled and accessible to the invoking user
- An existing QCOW2 disk image

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace
```

## Validate and run

Edit `configs/linux.toml` for your host paths, then:

```sh
vectolith-vm validate configs/linux.toml
vectolith-vm start configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm status /run/user/1000/vectolith/example.sock
vectolith-vm shutdown /run/user/1000/vectolith/example.sock
```

The disk must already exist. Create one with QEMU's disk utility, for example:
`qemu-img create -f qcow2 /path/to/guest.qcow2 40G`.

## Project status

This repository is an early development foundation, not a production-ready
hypervisor. Before production use, the runtime needs durable state recovery,
robust daemon supervision, safe shutdown verification, storage lifecycle
management, network isolation, device policy, firmware/TPM provisioning,
resource accounting, and integration tests against real guests.
