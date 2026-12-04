# Changelog

All notable changes to this project are documented here.
The format follows Keep a Changelog. The project is not yet tagged for release;
everything below is under Unreleased.

## Unreleased

### Added
- `ubuntu-tcg-devbox.sh`: local Ubuntu 24.04 dev box on QEMU TCG, no KVM or
  cloud account required. Subcommands: deps, preflight, prepare, start [--wait],
  verify, stop, status, ssh, logs, snapshot, new-overlay, discard-overlay,
  destroy [--purge].
- `start --wait` polls for a real SSH banner rather than a TCP accept, so
  socket-activated sshd under TCG no longer produces a false failure.
- CI workflow running build, test, rustfmt check, clippy (deny warnings) and
  shellcheck on the dev box script.
- ARCHITECTURE, CONTRIBUTING and SECURITY documents.

### Fixed
- Workspace did not compile: a doc comment sat in the middle of an item in
  `vm-core`, `FirmwareConfig` had no `Default`, `vmctl`/`vmd` were missing
  declared dependencies, and `vm-state` passed `u64` values to rusqlite
  parameters that require `i64`.
- `operations` and `disk_allocations` tables were missing timestamp columns
  that the read paths expected; schema version is now 10.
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
