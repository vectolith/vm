# QEMU process supervision

The initial Linux runtime supervises QEMU using its pidfile, Linux `/proc`
process metadata, and a VM-specific QMP Unix socket.

## Process identity

A pidfile is not accepted as proof of liveness by itself. The runtime reads
`/proc/<pid>/cmdline` and verifies that the process is a QEMU system emulator
and that its command line contains the exact QMP socket configured for the VM.
This reduces the risk of treating a reused PID as the VM process.

## Shutdown behavior

- `shutdown` sends QMP `system_powerdown`, then waits for the QEMU process
  to exit.
- The default graceful-shutdown timeout is 120 seconds.
- If the timeout expires, the command reports that QEMU is still running and
  leaves the registry record in `stopping`.
- `force-stop` sends QMP `quit` and waits for process exit. This is a hard
  power-off and can lose guest data.
- Successful exit removes the runtime pidfile and QMP socket and moves the
  registry record to `stopped`.

## Reconciliation

`vectolith-vm reconcile` is a read-only diagnostic operation. It reports
registry lifecycle state against verified QEMU process identity, queries the
QMP block inventory for live instances, and prints the registry's expected
hot-attached disk inventory. It does not modify registry state, restart or
stop guests, remove files, or attempt automatic repair.

A missing process for a registry state that expects an active VM is reported
as drift. An unverifiable PID identity is reported separately from an absent
process. If QMP cannot be reached, the block inventory is marked unavailable;
it must not be interpreted as an empty inventory.

The runtime projects QMP `query-block` entries into a small normalized
inventory containing the device name, QEMU device identifier, block node name,
and image filename when those fields are present. The parser accepts the
documented `inserted.file` and `inserted.image.filename` filename forms and
does not treat absent optional fields as an empty inventory.

Reconciliation compares registered hot-attached disks against QMP using the
device identifier, node name, and image filename. It distinguishes confirmed
missing devices, confirmed mismatches, unexpected VECTOLITH-named devices,
and fields that cannot be verified from the returned QMP shape. The initial
boot disk is not yet included in the device-by-device comparison. This is
read-only reporting; it never changes registry state or guest devices.

QEMU's `query-block` response is a versioned interface whose optional fields
may be absent. An unavailable or malformed response is reported separately
from a valid empty array. Corrective actions must be separately designed,
explicitly authorized, and auditable; reconciliation itself is non-destructive.

## Boundaries

The runtime remains a single-host supervision foundation. The `vmd` service
provides a multi-tenant API and leased provisioning worker, but it is not yet a
hardened system service or crash-proof orchestration system. Host reboot recovery is conservative; persisted process start-time identity
and a dedicated long-running supervisor remain future work. The runtime
contains a cgroup v2 controller for CPU quota, memory ceiling, process count,
usage inspection, and kernel-mediated group termination. The daemon requires
a delegated cgroup root at startup and provisions QEMU through
`start_with_cgroup`, attaching the launcher in the child pre-exec phase so
the daemonized process inherits membership. Per-instance cgroup identity and
limits are persisted and checked during startup recovery.

## Service startup readiness

The runtime crate exposes `startup::reconcile_before_ready` as the mandatory
recovery phase for a future service process. The service must keep its external
readiness endpoint false and must not accept provisioning or workload execution
while this phase is running.

Startup reconciles the host runtime registry first, then tenant-level instances
through their durable runtime bindings. It returns both reports and a readiness
decision. Ambiguous process identity, unavailable QMP state, missing or invalid
runtime bindings, and failed logical-state transitions keep readiness blocked.
The routine does not start or terminate guests.

The `vmd` daemon now calls this before enabling its provisioning worker
and exposes the result through `GET /health/ready`. Host preflight additionally
requires an accessible `/dev/kvm`, the QEMU system binary, `qemu-img`, and
private daemon-owned state, disk, and runtime directories.

## Provisioning execution

The daemon worker claims accepted operations through SQLite leases, renews the
lease while work is in progress, and binds the runtime VM to the tenant-owned
logical instance in the same transaction that marks the operation successful.
It creates a per-instance overlay beneath the private disk root and validates
the QCOW2 backing chain and virtual capacity before QEMU launch.

On restart, an expired operation can be reclaimed. A `reserved` or `creating`
disk journal entry is reconciled conservatively: an absent target can be
created; an existing target is adopted only after exact backing-chain and
capacity checks; a symlink, non-regular file, mismatch, or unreadable image is
not overwritten or removed. An `allocated` entry with a missing target is
treated as a hard inconsistency rather than silently recreated.

The daemon now requires `VECTOLITH_VM_CGROUP_ROOT` to identify a service-owned
delegated cgroup v2 subtree. Preflight validates that cpu, memory, and pids
controllers are available and enabled before readiness can be established; this
requirement applies whether the accelerator is KVM or TCG, since resource
isolation is independent of emulation mode. Each provisioned instance receives a
deterministic UUID-named cgroup with a memory ceiling equal to its guest RAM plus
the fixed QEMU host-memory overhead, a CPU quota equal to its requested vCPU
count, a 100 ms quota period, and a 4096-process ceiling.
Provisioning uses `Runtime::start_with_cgroup`, placing the QEMU launcher in
the cgroup before exec so the daemonized QEMU process inherits membership.
After QMP becomes available, the worker verifies the pidfile process identity
and confirms that the QEMU PID appears in that instance's `cgroup.procs`
before it commits provisioning success.

An existing instance cgroup is reused only when it is a real directory and
contains no processes; a populated cgroup is never reconfigured. Normal
instance stop/delete lifecycle and automated disk reclamation are not yet
implemented. During failed-provisioning cleanup, compute and disk capacity
reservations are released only after the runtime is verified stopped, the
instance cgroup is confirmed absent or successfully removed, and its durable
cgroup binding is cleared under the active operation lease. Populated,
unreadable, or otherwise ambiguous cgroups retain their binding and capacity
reservations for operator/recovery handling. The runtime process identity
still relies on pidfile plus `/proc/<pid>/cmdline` and QMP socket matching.
Guest-agent readiness and crash testing on a real KVM host remain required
before production acceptance.

### Durable cgroup identity (schema v11)

The tenancy database records an immutable cgroup binding for each provisioned instance before QEMU launch. The record contains the canonical delegated cgroup root, the canonical instance UUID as its relative cgroup name, and the memory, CPU quota/period, and PID ceilings applied to that group. Binding writes require the active provisioning-operation lease; a retry may reuse an identical binding but cannot silently change its root or limits. This is durable identity metadata, not proof that the kernel still has the group or that a process remains attached. Startup reconciliation verifies the live cgroup directory, kernel-reported control values, and QEMU PID membership before the service can claim the instance is healthy. A missing binding, missing cgroup, mismatched limit, unreadable pidfile, or missing QEMU membership is an unresolved recovery condition and blocks readiness. Legacy instances without a binding are unmanaged from the cgroup perspective and must not be represented as resource-isolated.

Failed-provisioning cleanup clears the durable cgroup binding only after the runtime is verified stopped and the cgroup is confirmed absent or successfully removed as empty. The metadata deletion is protected by the active operation lease. If the cgroup is populated, inspection fails, or the lease is no longer owned, the binding is retained for operator/recovery review.

### QEMU host-memory overhead

The daemon reserves and applies an additional 256 MiB per instance above guest RAM for QEMU process overhead. This amount is included in host capacity admission and the cgroup `memory.max` ceiling; guest-visible RAM remains unchanged. Tenancy schema v12 adds the same overhead to active legacy compute reservations during migration so existing reservations remain consistent with the new admission calculation. The fixed allowance is a conservative initial policy, not a universal upper bound for every device model or workload; host validation must measure actual QEMU resident memory under representative workloads before production capacity is finalized.

The cgroup runtime also exposes per-instance `memory.events` counters (including OOM and OOM-kill events) and `cpu.stat` usage/throttling counters. These are low-level cumulative kernel counters; the service must sample and persist deltas before presenting rates or alert thresholds. No metrics endpoint or telemetry exporter is claimed by this change.
