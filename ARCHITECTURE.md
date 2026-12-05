# Architecture

## Crates

- **vm-core** — domain types and invariants: applications, tenants, instances,
  workloads, resource profiles, instance state machine, firmware configuration.
  No I/O.
- **vm-storage** — QCOW2 disk lifecycle through `ManagedDiskRoot`: create,
  inspect, check, snapshot, attach and detach. Shells out to `qemu-img` and
  verifies results rather than assuming them.
- **vm-runtime** — host-side execution: QEMU process startup, QMP inventory,
  recovery of orphaned processes, and cgroup v2 resource limits.
- **vm-state** — SQLite-backed tenancy store. Owns the schema (currently
  version 10) and all migrations, capacity reservations, disk allocations,
  runtime bindings and provisioning operations.

## Binaries

- **vectolith-vm** (`apps/vmctl`) — operator CLI: validate config, create and
  inspect disks, snapshots, start/stop, attach/detach, status, reconcile.
- **vectolith-vmd** (`apps/vmd`) — service daemon. Claims provisioning
  operations from the store and drives them through the runtime, with a
  heartbeat and a documented failure path.

## Data flow

1. `vmctl` writes an operation into `vm-state`.
2. `vmd` claims it, reserves capacity, allocates a disk, starts QEMU through
   `vm-runtime`, and binds the runtime to the instance.
3. State transitions are validated against the instance state machine; host
   execution state is tracked separately from logical state.

## Dev box

`ubuntu-tcg-devbox.sh` is independent of the Rust crates. It boots a stock
Ubuntu 24.04 cloud image under QEMU TCG with a checksum-verified base image, a
disposable overlay, and a separate `/work` disk, then proves the guest is
usable via `verify`.
