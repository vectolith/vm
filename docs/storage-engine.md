# Storage engine

The `vm-storage` crate owns QCOW2 image operations and deliberately exposes
storage metadata and operations independently of the QEMU runtime crate.

## Implemented operations

- Create a QCOW2 image with a virtual size in bytes. Existing paths are never overwritten.
- Inspect format, virtual capacity, and allocated size using `qemu-img info --output=json`.
- Run a non-repairing consistency check using `qemu-img check`.
- Create, list, restore, and delete internal QCOW2 snapshots.

## Safety boundaries

The CLI accepts absolute paths. Snapshot names are restricted to 1-64 ASCII
letters, digits, hyphens, and underscores. All qemu-img arguments are passed
as separate process arguments; they are not interpolated into a shell command.

Internal snapshot creation, restore, and deletion require the disk to be
registered to at least one VM and every VM referencing it to be stopped. The
CLI checks registry lifecycle state and verifies that no matching QEMU process
is live before it allows a mutation. Use `--registry` to select a non-default
registry path. Restoring a snapshot rewinds disk contents and can discard
subsequent writes.

The registry is a single-writer local JSON store, not a cross-process lock.
Consequently, the check is a guardrail for normal CLI operation, not a
transactional exclusion mechanism against a separately launched QEMU process
or another process modifying the registry concurrently. Do not modify disks
outside VECTOLITH while a VM is starting or running.

The consistency check is read-only. No automatic repair is attempted. Image
creation refuses existing paths, but disk resizing, backing-file chains,
external snapshots, hot attachment, and disk deletion are not implemented.

## CLI

```sh
vectolith-vm create-disk /absolute/path/guest.qcow2 40
vectolith-vm inspect-disk /absolute/path/guest.qcow2
vectolith-vm check-disk /absolute/path/guest.qcow2
vectolith-vm snapshot-create /absolute/path/guest.qcow2 before-upgrade
vectolith-vm snapshot-list /absolute/path/guest.qcow2
vectolith-vm snapshot-restore /absolute/path/guest.qcow2 before-upgrade
vectolith-vm snapshot-delete /absolute/path/guest.qcow2 before-upgrade
```

The size argument for `create-disk` is GiB. The storage library API accepts
bytes.
