# VECTOLITH VM

VECTOLITH VM is an independently managed virtualization engine for Linux hosts.
The initial execution backend is KVM/QEMU. VECTOLITH owns VM configuration,
validation, lifecycle orchestration, and management interfaces rather than
delegating its product architecture to libvirt.

VECTOLITH VM is an application-agnostic virtualization service that provides
isolated, persistent computing environments to integrating applications.
Applications can provision instances for their own users and authorize agents,
models, and application workers to execute tasks inside those environments.

The application account owns the instance assignment; individual models and
agents are scoped workloads operating within it. VECTOLITH owns provisioning,
instance identity, lifecycle, resource policy, storage, supervision, and
integration contracts. Integrators should not need direct access to QEMU,
QMP, host paths, or privileged host operations.

The native CLI is an administrative and development client, not the product
boundary. The integration surface is a versioned HTTP API, with language-specific
SDKs, execution interfaces, and asynchronous events planned. The initial
execution backend is Linux KVM/QEMU. The daemon exposes startup-gated health
endpoints and authenticated, tenant-scoped instance provisioning and read routes.
Provisioning is asynchronous and reports durable operation state.

Application credential storage and security assumptions are documented in [Application authentication](docs/application-authentication.md).

See [Product and service architecture](docs/product-and-service-architecture.md)
for the tenancy model, service boundaries, execution contract, security
requirements, and implementation sequence. See [Service daemon](docs/service-daemon.md)
for daemon configuration and health endpoints.

## Initial scope

- Linux x86_64 host with KVM available through `/dev/kvm`
- QEMU as the initial virtual-machine monitor
- QMP over a Unix-domain socket for machine control
- Declarative TOML VM configuration
- Rust workspace and native `vectolith-vm` CLI
- Linux guests first; Windows guest compatibility is a planned target

macOS guests are not supported by the generic Linux-host backend. Any future
macOS capability must be separately designed for compliant Apple-branded
hardware and applicable Apple licensing terms.

## Requirements

- Linux x86_64
- Rust stable toolchain
- `qemu-system-x86_64`
- `qemu-img`
- KVM enabled and accessible to the invoking user (optional for the CLI and
  the TCG dev box; the daemon falls back to TCG emulation when `/dev/kvm` is
  unavailable)
- An existing QCOW2 disk image
- For the service daemon: a delegated cgroup v2 subtree with the `cpu`,
  `memory` and `pids` controllers enabled (see [Run the service daemon](#run-the-service-daemon))

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace
```

## Try it without KVM (Ubuntu TCG devbox)

`ubuntu-tcg-devbox.sh` brings up a real Ubuntu 26.04 LTS guest with QEMU TCG
software emulation. It needs no KVM, no nested virtualization and no cloud
account, so it runs on plain VMs, CI runners and containers. Everything is
local under `$HOME/ubuntu-tcg-devbox`.

```sh
./ubuntu-tcg-devbox.sh deps        # report missing host tools
./ubuntu-tcg-devbox.sh preflight   # check host, disk and SSH key
./ubuntu-tcg-devbox.sh prepare     # download base image, build disks and seed
./ubuntu-tcg-devbox.sh start --wait # boot, wait for a real SSH banner
./ubuntu-tcg-devbox.sh verify      # seven checks inside the guest
./ubuntu-tcg-devbox.sh ssh         # interactive shell as the guest user
./ubuntu-tcg-devbox.sh logs        # serial console output
./ubuntu-tcg-devbox.sh stop
```

Defaults are 2 vCPU, 3072 MiB RAM, a 24 GiB system disk and a 16 GiB `/work`
disk, with guest SSH forwarded to `127.0.0.1:2222`. Override with
`VM_CPUS`, `VM_RAM_MIB`, `VM_SYSTEM_DISK`, `VM_WORK_DISK`, `SSH_PORT`
or `VM_ROOT`.

```sh
VM_CPUS=4 VM_RAM_MIB=6144 ./ubuntu-tcg-devbox.sh prepare
```

```sh
./ubuntu-tcg-devbox.sh snapshot before-upgrade   # snapshot the system overlay
./ubuntu-tcg-devbox.sh discard-overlay           # roll back to the base image
./ubuntu-tcg-devbox.sh destroy --purge           # remove every artifact
```

Measured on a 2 vCPU host without KVM: first boot reaches a working SSH
session in about 144 seconds, later boots in about 164 seconds, and `verify`
passes all seven checks. TCG emulates every guest instruction in software, so
guest CPU work is roughly an order of magnitude slower than native. Use this
to validate images, cloud-init and provisioning on hosts where KVM is not
available; use the KVM backend for real workloads.

`/work` is partitioned and formatted once. Later boots mount it as-is, so data
survives reboots and `discard-overlay`; only `destroy` removes it.

## Storage management

Create and inspect QCOW2 disks through the VECTOLITH storage layer:

```sh
vectolith-vm create-disk /var/lib/vectolith-vm/disks/linux.qcow2 40
vectolith-vm inspect-disk /var/lib/vectolith-vm/disks/linux.qcow2
```

Disk creation refuses to overwrite an existing path. The storage crate invokes
`qemu-img` directly and exposes backend-independent disk metadata to the rest
of the workspace. It also supports read-only consistency checks and internal
QCOW2 snapshot operations:

```sh
vectolith-vm check-disk /var/lib/vectolith-vm/disks/linux.qcow2
vectolith-vm snapshot-create /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade
vectolith-vm snapshot-create /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade --registry /path/to/registry.json
vectolith-vm snapshot-list /var/lib/vectolith-vm/disks/linux.qcow2
vectolith-vm snapshot-restore /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade
vectolith-vm snapshot-delete /var/lib/vectolith-vm/disks/linux.qcow2 before-upgrade
```

Snapshot creation, restoration, and deletion require the disk to belong to a
registered VM and all VMs using that disk to be stopped. The CLI checks both
registry lifecycle state and the matching QEMU process before mutation. The
registry path can be supplied with `--registry`; otherwise the default
registry is used. Restoring a snapshot rewinds the virtual disk contents.
The current consistency check reports errors; it does not attempt repair.
Live VirtIO disk hot-plug is available through QMP:

```sh
vectolith-vm attach-disk /run/user/1000/vectolith/example.sock /var/lib/vectolith-vm/disks/data.qcow2 data01
vectolith-vm detach-disk /run/user/1000/vectolith/example.sock data01 --timeout-secs 30
vectolith-vm disk-list /run/user/1000/vectolith/example.sock
```

The target VM must be registered and running. The guest operating system must
support VirtIO block devices and recognize the attached disk before it can be
used. The registry records device ID, canonical disk path, QEMU block-node
name, and attachment time. Use `disk-list` to inspect the recorded inventory.
Registered disks are reattached during the next VM startup; startup fails
closed and powers down the VM if a recorded disk cannot be restored. Detach
waits for QEMU's `DEVICE_DELETED` event and removes the block node; the guest
must unmount and flush the disk before requesting detach. Registry persistence
is local and single-writer, not a substitute for a transactional daemon store.
External snapshot chains remain future work.

## Validate and run

Edit `configs/linux.toml` for your host paths, then:

```sh
vectolith-vm validate configs/linux.toml
vectolith-vm start configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm status /run/user/1000/vectolith/example.sock
vectolith-vm shutdown /run/user/1000/vectolith/example.sock --timeout-secs 120
# Explicit forced power-off (not a guest OS shutdown):
vectolith-vm force-stop /run/user/1000/vectolith/example.sock
# Reconcile registry state with live QEMU processes:
vectolith-vm reconcile
# Explicit forced power-off (not a guest OS shutdown):
vectolith-vm force-stop /run/user/1000/vectolith/example.sock --timeout-secs 15
```

## VM registry

The CLI stores VM definitions and lifecycle metadata in a JSON registry.
By default the registry is written to `$XDG_STATE_HOME/vectolith-vm/registry.json`,
or `$HOME/.local/state/vectolith-vm/registry.json` when XDG state is not set.
Override this path with `--registry` on commands that use the registry.

```sh
vectolith-vm list
vectolith-vm show 00000000-0000-4000-8000-000000000001
vectolith-vm start configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm shutdown /run/user/1000/vectolith/example.sock
```

The runtime verifies the QEMU PID against its process command line and the
VM's exact QMP socket before treating it as live. Graceful shutdown requests
guest OS power-down and waits for the QEMU process to exit. The explicit
`force-stop` command uses QMP `quit` and can cause guest data loss.

The registry uses atomic file replacement to reduce the chance of a partially
written state file. It is currently intended for a single local CLI writer;
it is not yet a multi-process daemon database. A VM remains in `stopping`
after a graceful shutdown request until process supervision is implemented.

## Run the service daemon

`vectolith-vmd` is the long-running service: it reconciles state, exposes
health endpoints and serves the authenticated tenant API. Build it and point it
at a private data directory:

```sh
cargo build --release -p vmd
export VECTOLITH_VM_DATA_DIR=/var/lib/vectolith-vm   # absolute, owned by the daemon user, mode 0700
export VECTOLITH_VM_LISTEN=127.0.0.1:8080
```

Resource limits are enforced through a delegated cgroup v2 subtree, and the
daemon refuses to start without one. Preflight requires `cpu`, `memory` and
`pids` to be available and enabled inside `VECTOLITH_VM_CGROUP_ROOT`:

```sh
sudo mkdir -p /sys/fs/cgroup/vectolith-vm
echo "+cpu +memory +pids" | sudo tee /sys/fs/cgroup/cgroup.subtree_control
echo "+cpu +memory +pids" | sudo tee /sys/fs/cgroup/vectolith-vm/cgroup.subtree_control
sudo chown vectolith:vectolith /sys/fs/cgroup/vectolith-vm
export VECTOLITH_VM_CGROUP_ROOT=/sys/fs/cgroup/vectolith-vm
```

On a systemd host, do this from a unit with `Delegate=yes` so the delegation
survives reboots. Then start the daemon and wait for readiness:

```sh
./target/release/vectolith-vmd &
curl -fsS http://127.0.0.1:8080/health/ready
```

Readiness returns HTTP 503 with an unresolved-item count while host preflight or
startup reconciliation has open items; instance creation is rejected until it is
clear. The listener is loopback-only by design. Configuration, startup order and
the readiness contract are in [Service daemon](docs/service-daemon.md); the
tenant API is in [HTTP API](docs/http-api.md) and [openapi.yaml](openapi.yaml),
with a dependency-free client in `examples/python`.

## Project status

This repository is an early development foundation, not a production-ready
virtualization service. The service daemon performs startup reconciliation,
exposes health endpoints, and serves an authenticated tenant API: provisioning,
instance and operation reads, tenant-scoped API keys and idempotent requests.
The daemon now runs on KVM hosts and, when `/dev/kvm` is unavailable, on QEMU
TCG software emulation, so it can be evaluated on ordinary VMs, CI runners and
containers. The contract is documented in [HTTP API](docs/http-api.md) and
[openapi.yaml](openapi.yaml), with a dependency-free Python client under
`examples/python`.

Still outstanding: lifecycle control endpoints (start, stop, delete) on top of
the existing state machine, robust ongoing daemon supervision, safe shutdown
verification, storage lifecycle management, network isolation, device policy,
firmware/TPM provisioning, resource accounting, and integration tests against
real guests in CI.


## Base image

The GPU base image is mirrored into this account so pulls are ours.

- Mirror: ghcr.io/vectolith/ash-prime-base:v9
- Source: gcr.io/kaggle-gpu-images/python@sha256:fc720c15545eb096a510e1f085b17fc118387a007599424d953a4f327b71cacf, pinned in [scripts/pull-base-image.sh](scripts/pull-base-image.sh). The source tag is never followed, so the mirror cannot drift between runs; re-pin deliberately by editing PIN_DIGEST.
- Digest check: before the copy the registry must serve exactly the pinned manifest, and after the copy the mirror is re-hashed and compared to it. Any mismatch exits non-zero.
- Requires GH_TOKEN with write:packages in the environment. Never commit it.
- Layers stream registry to registry, so no local disk is consumed.

    export GH_TOKEN=...
    ./scripts/pull-base-image.sh
