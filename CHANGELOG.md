# Changelog

All notable changes to this project are documented here.
The format follows Keep a Changelog. No version has been released yet, so
everything below is under Unreleased.

## Unreleased

### Added
- cgroup v2 enforcement for provisioned instances: preflight requires a
  delegated `VECTOLITH_VM_CGROUP_ROOT` with cpu, memory and pids controllers,
  each instance gets a UUID-named cgroup with CPU quota, memory ceiling and
  process limit, QEMU is launched into that cgroup before exec, and membership
  is verified before provisioning commits. Durable cgroup identity is stored in
  tenancy schema v11 and re-verified on recovery; startup fails closed when a
  binding, cgroup or limit no longer matches.
- Per-instance `memory.events` (OOM and OOM-kill) and `cpu.stat` usage and
  throttling counters.
- Lease-guarded capacity release: compute and disk reservations are only
  reclaimed by the worker that still owns the live operation lease.
- `ubuntu-tcg-devbox.sh`: local Ubuntu 24.04 dev box on QEMU TCG, no KVM or
  cloud account required. Subcommands: deps, preflight, prepare, start [--wait],
  verify, stop, status, ssh, logs, snapshot, new-overlay, discard-overlay,
  destroy [--purge].
- `start --wait` polls for a real SSH banner rather than a TCP accept, so
  socket-activated sshd under TCG no longer produces a false failure.
    - `e2e.sh` exercises the complete customer-visible lifecycle against a real
      daemon and a real guest: register application, tenant, API key and image,
      create an instance, wait for `ready`, SSH into the guest, stop, start, and
      delete. Every step asserts its own outcome and the run writes a transcript
      for evidence.
    - `e2e.sh` delegates its own cgroup v2 subtree when
      `VECTOLITH_VM_CGROUP_ROOT` is unset, so the harness runs unattended on a
      fresh host or CI runner while still proving the same enforcement path.
    - CI workflow running build, test, rustfmt check, clippy (deny warnings) and
      shellcheck on the dev box script and the end-to-end script.
    - End-to-end CI workflow that boots a real guest (QEMU TCG, no KVM on hosted
      runners) and runs the full lifecycle, uploading the transcript as a build
      artifact.
- ARCHITECTURE, CONTRIBUTING and SECURITY documents.

### Fixed
- Workspace did not compile: a doc comment sat in the middle of an item in
  `vm-core`, `FirmwareConfig` had no `Default`, `vmctl`/`vmd` were missing
  declared dependencies, and `vm-state` passed `u64` values to rusqlite
  parameters that require `i64`.
- `operations` and `disk_allocations` tables were missing timestamp columns
  that the read paths expected; schema version is now 12 (v10 timestamp column,
  v11 cgroup bindings, v12 QEMU host-memory overhead on active reservations).
- cgroup limits accepted zero-sized CPU, memory and disk requests; each limit
  now has a documented floor.
- `disk_setup` used `table` instead of the cloud-init `table_type` key, which
  logged a schema validation error on every boot.
- `/work` was owned by root after cloud-init ran; ownership is now set to the
  guest user.
- The work disk was partitioned and formatted on every boot. It is now
  partitioned and formatted only when unformatted, and the fstab entry is
  written once, so guest data survives reboots.
- `stop` gave up after 30 seconds and left QEMU running, and `destroy` then
  deleted disks under a live process; stop now escalates to SIGKILL and destroy
  refuses to run while a guest is alive.
- `verify` reported a false negative when ssh printed its startup output.
- 18 clippy warnings, and the whole workspace is now rustfmt clean.
