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

## Private managed disk namespace

`vm-storage::ManagedDiskRoot` establishes a service-owned disk directory.
The configured path must be absolute; a missing final directory is created
with mode `0700`. Existing roots are rejected if they are symlinks, are not
directories, or grant any group/other permissions. The path is canonicalized,
and instance overlay names are derived solely from the logical instance UUID;
the API does not accept a caller-selected filename. The daemon must run under
the account that owns this directory and must keep all untrusted workloads
outside that account and directory. The root helper currently validates mode
and path identity; it does not yet provide an open-directory file-descriptor
API or eliminate all same-UID filesystem races. It must therefore be treated
as a path-policy primitive, not as a complete hostile-local-user boundary.

## Backed instance overlays

The storage crate exposes `create_qcow2_overlay(backing_image, target)` for
creating a writable QCOW2 overlay over an existing QCOW2 image. It requires
absolute paths, a regular existing backing file, an existing target parent
directory, and a target that does not already exist. The backing path and
target parent are canonicalized before the `qemu-img create` invocation, and
the backing format is explicitly declared as QCOW2. The operation does not
modify the backing image. The capacity-aware variant
`create_qcow2_overlay_with_capacity(backing_image, target, capacity_bytes)`
rejects a capacity smaller than the backing image and verifies the resulting
overlay's guest-visible virtual size against the requested capacity.

The durable image catalog now lives in `vm-state` (introduced in schema version 7; the current tenancy schema is version 9).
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

## Durable per-instance disk allocation journal

The tenancy database now stores one disk-allocation record per logical
instance (schema version 8). A reservation captures the selected image
reference, canonical backing path, service-selected absolute overlay path,
guest-visible capacity, timestamps, and lifecycle state. The unique instance
key prevents duplicate allocation, and a unique overlay-path index prevents
two instances from claiming the same target.

The journal transitions are deliberately narrow:
- `reserved`: metadata is committed before filesystem mutation.
- `creating`: the overlay worker has begun the external disk operation.
- `allocated`: overlay creation and post-creation inspection have completed.
- `failed`: the allocation attempt failed and requires operator or recovery
  handling.

Startup recovery can enumerate `reserved` and `creating` records through
`list_incomplete_disk_allocations()`. It must inspect the recorded target
before deciding whether to resume, adopt, or quarantine it; it must not blindly
overwrite or delete an existing file.

Journal mutations are bound to a live provisioning claim. Both
`reserve_disk_allocation` and `transition_disk_allocation` require the
operation ID and worker ID, and verify inside an immediate SQLite transaction
that the operation is a running `provision_instance` operation for the same
instance, is still owned by that worker, and has an unexpired lease. This
prevents stale or unrelated workers from reserving or advancing an allocation.
The journal still does not create overlays, enforce a daemon-private storage
root, verify target ownership, reconcile interrupted `qemu-img` calls, or
reserve aggregate host capacity. Those controls remain mandatory before
provisioning is enabled.

## Aggregate host capacity reservations

Tenancy schema version 9 adds one durable capacity reservation per logical
instance and backfills existing instance resource profiles during migration.
Previously allocated disk records retain disk reservations; active lifecycle
states retain compute reservations. Admission is serialized with an SQLite immediate transaction and
sums active CPU, memory, and virtual-disk reservations across all daemon
processes sharing the database. An identical retry is idempotent; a different
resource request for the same instance is rejected. A request exceeding any
configured host ceiling fails before overlay creation or QEMU launch.

The daemon derives initial ceilings from available logical CPUs,
`MemAvailable` in `/proc/meminfo`, and available filesystem bytes on the
service data volume, reserving one logical CPU, 1 GiB of memory, and 1 GiB of
filesystem space for the host and daemon. CPU/memory reservations are released only after QEMU is
verified stopped. Disk capacity remains reserved until the managed overlay is
safely removed. The deletion path is not implemented yet, so disk reservations
are intentionally retained. These are admission reservations, not cgroup
enforcement: they are not yet aware of container/cgroup memory limits, CPU
quotas, external host workloads, or storage growth beyond the requested virtual
capacity. Operators must treat the values as a conservative single-host
admission ceiling, not as complete resource isolation.

## Existing image operations

The storage layer also creates and inspects QCOW2 images, reports virtual and
allocated capacity, runs non-repairing consistency checks, and supports
internal snapshot creation, listing, restoration, and deletion. Snapshot
mutations require all registered VMs using the disk to be stopped.
