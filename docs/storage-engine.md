# Storage and runtime disk management

The `vm-storage` crate owns QCOW2 image operations independently of the QEMU
runtime. The runtime uses QMP for live VirtIO block-device management.

## Persistent attached-device inventory

Each VM registry record stores additional disks in a backwards-compatible
`attached_disks` map. Each entry records:

- Stable device ID used by QMP
- Canonical QCOW2 image path
- QEMU block-node name
- Attachment timestamp

The CLI records an attachment only after QMP confirms both block-node and
device creation. It removes the registry entry only after QEMU acknowledges
`device_del`, emits the matching `DEVICE_DELETED` event, and accepts
`blockdev-del`.

On VM startup, the CLI reattaches every disk in the registry before marking
the VM Running. If a disk is missing or QEMU rejects an attachment, startup
is treated as failed and the runtime attempts to power down the partially
started VM. This is fail-closed behavior; operators must resolve the storage
problem before retrying.

## Commands

```sh
vectolith-vm attach-disk /run/user/1000/vectolith/vm.qmp /var/lib/vectolith-vm/data.qcow2 data01
vectolith-vm disk-list /run/user/1000/vectolith/vm.qmp
vectolith-vm detach-disk /run/user/1000/vectolith/vm.qmp data01 --timeout-secs 30
```

The VM must be registered, marked Running, and have a matching live QEMU
process. Before detaching, the guest must unmount the filesystem and flush
pending writes. A timeout while waiting for `DEVICE_DELETED` leaves the
registry entry intact so that the operator can inspect and reconcile the
device state; do not blindly retry with a different device ID.

## Important operational boundary

The registry currently provides atomic file replacement and an in-process
mutex, but it is a single-writer JSON store. It does not provide a cross-process
lease or transactional coordination with independently launched QEMU
processes. Production deployment requires a supervised daemon, exclusive VM
ownership/locking, durable operation journals, and runtime reconciliation
between QMP inventory and the registry.

## Backed instance overlays

The storage crate exposes `create_qcow2_overlay(backing_image, target)` for
creating a writable QCOW2 overlay over an existing QCOW2 image. It requires
absolute paths, a regular existing backing file, an existing target parent
directory, and a target that does not already exist. The backing path and
target parent are canonicalized before the `qemu-img create` invocation, and
the backing format is explicitly declared as QCOW2. The operation does not
modify the backing image.

The durable image catalog now lives in `vm-state` (schema version 7).
`ManagedImage` records an opaque reference, guest OS, QCOW2 format, SHA-256,
canonical backing path, virtual capacity, and enabled state. Registration
rejects duplicate references, canonicalizes the path, and hashes the backing
file before persisting the record. Resolution accepts only the opaque
reference and re-hashes the backing file before returning it; a changed image
fails closed with a digest-mismatch error. The catalog is global service
metadata, not tenant-owned data.

This is still not a complete image supply chain. Catalog registration is a
privileged service operation, not an HTTP endpoint. The operator must verify
image provenance and inspect QCOW2 metadata before registration; the current
catalog records the supplied virtual size but does not independently inspect
that value. File permissions and storage policy must prevent untrusted
processes from replacing registered backing files. Never pass a requester's
`image_reference` directly as a filesystem path. Signature verification,
trusted publisher policy, catalog administration/disable workflow, tenant disk
allocation, quota reservation, and recovery of interrupted overlay creation
remain separate requirements; an overlay alone does not make an instance
bootable or safe to expose to a tenant.

## Existing image operations

The storage layer also creates and inspects QCOW2 images, reports virtual and
allocated capacity, runs non-repairing consistency checks, and supports
internal snapshot creation, listing, restoration, and deletion. Snapshot
mutations require all registered VMs using the disk to be stopped.
