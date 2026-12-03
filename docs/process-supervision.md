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

`vectolith-vm reconcile` compares registry states with live QEMU processes:

- `starting` with no matching process becomes `failed`.
- `running` with no matching process becomes `failed`.
- `stopping` with no matching process becomes `stopped`.

Reconciliation does not automatically restart guests or kill unknown
processes. A stale PID is only cleaned when it can be shown not to identify
the configured QEMU instance.

## Boundaries

This is a single-host, single-writer supervision foundation. It is not yet a
system service, multi-user daemon, watchdog, or crash-proof orchestration
system. Host reboot recovery, process start-time identity, cgroups, resource
limits, and a dedicated long-running supervisor remain future work.
