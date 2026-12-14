# Architecture

## Crates

- **vm-core** — domain types and invariants: applications, tenants, instances,
  workloads, resource profiles, instance state machine, firmware configuration.
  No I/O.
- **vm-storage** — QCOW2 disk lifecycle through `ManagedDiskRoot`: create,
  inspect, check, snapshot, attach and detach. Shells out to `qemu-img` and
  verifies results rather than assuming them.
- **vm-runtime** — host-side execution: x86_64/AArch64 QEMU selection, UEFI
  firmware resolution, mandatory KVM preflight, QEMU process startup, QMP
  inventory, recovery of orphaned processes, and cgroup v2 resource limits.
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

## Local dev box

`ubuntu-tcg-devbox.sh` is a separate, explicitly invoked utility and is not
used by `vm-runtime` or the daemon. It uses QEMU TCG for local experimentation;
it is not a substitute for KVM and is unsuitable for validating the supported
service execution path. The daemon never invokes it or falls back to TCG.
