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
- `qemu-img`
- KVM enabled and accessible to the invoking user
- An existing QCOW2 disk image

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace
```

## Storage management

Create and inspect QCOW2 disks through the VECTOLITH storage layer:

```sh
vectolith-vm create-disk /var/lib/vectolith-vm/disks/linux.qcow2 40
vectolith-vm inspect-disk /var/lib/vectolith-vm/disks/linux.qcow2
```

Disk creation refuses to overwrite an existing path. The storage crate invokes
`qemu-img` directly and exposes backend-independent disk metadata to the rest
of the workspace. It also supports read-only consistency checks and internal
QCOW2 snapshot operations:

```sh
vectolith-vm check-disk /var/lib/vectolith-vm/disks/linux.qcow2
vectolith-vm snapshot-create /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade
vectolith-vm snapshot-create /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade --registry /path/to/registry.json
vectolith-vm snapshot-list /var/lib/vectolith-vm/disks/linux.qcow2
vectolith-vm snapshot-restore /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade
vectolith-vm snapshot-delete /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade
```

Snapshot creation, restoration, and deletion require the disk to belong to a
registered VM and all VMs using that disk to be stopped. The CLI checks both
registry lifecycle state and the matching QEMU process before mutation. The
registry path can be supplied with `--registry`; otherwise the default
registry is used. Restoring a snapshot rewinds the virtual disk contents.
The current consistency check reports errors; it does not attempt repair.
Live VirtIO disk hot-plug is available through QMP:

```sh
vectolith-vm attach-disk /run/user/1000/vectolith/example.sock /var/lib/vectolith-vm/disks/data.qcow2 data01
vectolith-vm detach-disk /run/user/1000/vectolith/example.sock data01 --timeout-secs 30
vectolith-vm disk-list /run/user/1000/vectolith/example.sock
```

The target VM must be registered and running. The guest operating system must
support VirtIO block devices and recognize the attached disk before it can be
used. The registry records device ID, canonical disk path, QEMU block-node
name, and attachment time. Use `disk-list` to inspect the recorded inventory.
Registered disks are reattached during the next VM startup; startup fails
closed and powers down the VM if a recorded disk cannot be restored. Detach
waits for QEMU's `DEVICE_DELETED` event and removes the block node; the guest
must unmount and flush the disk before requesting detach. Registry persistence
is local and single-writer, not a substitute for a transactional daemon store.
External snapshot chains remain future work.

## Validate and run

Edit `configs/linux.toml` for your host paths, then:

```sh
vectolith-vm validate configs/linux.toml
vectolith-vm start configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm status /run/user/1000/vectolith/example.sock
vectolith-vm shutdown /run/user/1000/vectolith/example.sock --timeout-secs 120
# Explicit forced power-off (not a guest OS shutdown):
vectolith-vm force-stop /run/user/1000/vectolith/example.sock
# Reconcile registry state with live QEMU processes:
vectolith-vm reconcile
# Explicit forced power-off (not a guest OS shutdown):
vectolith-vm force-stop /run/user/1000/vectolith/example.sock --timeout-secs 15
```

## VM registry

The CLI stores VM definitions and lifecycle metadata in a JSON registry.
By default the registry is written to `$XDG_STATE_HOME/vectolith-vm/registry.json`,
or `$HOME/.local/state/vectolith-vm/registry.json` when XDG state is not set.
Override this path with `--registry` on commands that use the registry.

```sh
vectolith-vm list
vectolith-vm show 00000000-0000-4000-8000-000000000001
vectolith-vm start configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm shutdown /run/user/1000/vectolith/example.sock
```

The runtime verifies the QEMU PID against its process command line and the
VM's exact QMP socket before treating it as live. Graceful shutdown requests
guest OS power-down and waits for the QEMU process to exit. The explicit
`force-stop` command uses QMP `quit` and can cause guest data loss.

The registry uses atomic file replacement to reduce the chance of a partially
written state file. It is currently intended for a single local CLI writer;
it is not yet a multi-process daemon database. A VM remains in `stopping`
after a graceful shutdown request until process supervision is implemented.

## Project status

This repository is an early development foundation, not a production-ready
hypervisor. Before production use, the runtime needs durable state recovery,
robust daemon supervision, safe shutdown verification, storage lifecycle
management, network isolation, device policy, firmware/TPM provisioning,
resource accounting, and integration tests against real guests.


### Runtime disk hot-plug

Additional QCOW2 disks can be attached to a running VM through QMP:

```sh
vectolith-vm attach-disk /run/vectolith/vm.qmp /var/lib/vectolith-vm/data.qcow2 data01
vectolith-vm detach-disk /run/vectolith/vm.qmp data01
```

The VM must be registered and running. Attachment creates a QEMU block node
and a VirtIO block device. Detachment currently sends QMP `device_del` and
reports that removal was requested; it does not yet wait for the asynchronous
`DEVICE_DELETED` event or remove the associated block node. Guest-side
unmounting and flushing must happen before requesting removal.
