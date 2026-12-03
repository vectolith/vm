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

This is a single-host, single-writer supervision foundation. It is not yet a
system service, multi-user daemon, watchdog, or crash-proof orchestration
system. Host reboot recovery, process start-time identity, cgroups, resource
limits, and a dedicated long-running supervisor remain future work.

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

This is a startup integration boundary, not a running HTTP service or a
readiness endpoint by itself. The eventual daemon must call it before binding
or advertising its ready state, retain the report for diagnostics, and expose
a health/readiness contract that returns not-ready while recovery is blocked.
