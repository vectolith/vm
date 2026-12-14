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

- Linux x86_64 or AArch64 host with usable KVM access through `/dev/kvm`
- Architecture-matched QEMU: `qemu-system-x86_64` on x86_64 and `qemu-system-aarch64` on AArch64
- x86_64 guests use Q35 + OVMF; AArch64 guests use `virt` + AAVMF
- KVM is mandatory. TCG software emulation is disabled and there is no automatic fallback.
- QMP over a Unix-domain socket for machine control
- Declarative TOML VM configuration
- Rust workspace and native `vectolith-vm` CLI
- Ubuntu 26.04 Linux cloud images for both supported architectures

The separate `ubuntu-tcg-devbox.sh` script is an explicitly invoked local
developer utility. It does not participate in `vm-runtime` or daemon startup,
is never selected as a fallback, and is not a substitute for KVM integration
testing or CI guest-boot acceptance.

macOS guests are not supported by the generic Linux-host backend. Any future
macOS capability must be separately designed for compliant Apple-branded
hardware and applicable Apple licensing terms.

## Requirements

- Linux x86_64 or AArch64
- Rust stable toolchain
- KVM enabled and readable/writable by the invoking user at `/dev/kvm`
- `qemu-img` from `qemu-utils`
- x86_64: `qemu-system-x86` and `ovmf`
- AArch64: `qemu-system-arm` and `qemu-efi-aarch64`
- `genisoimage` for daemon cloud-init seed generation
- `openssh-client` for SSH key generation and `vmctl ssh`
- `curl` for the verified Ubuntu image helper
- An existing QCOW2 disk image
- For the service daemon: a delegated cgroup v2 subtree with the `cpu`,
  `memory` and `pids` controllers enabled (see [Run the service daemon](#run-the-service-daemon))

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

## Ubuntu 26.04 cloud images

The image helper downloads the official Ubuntu 26.04 server cloud image for
the selected host architecture, reads the published `SHA256SUMS` manifest,
and verifies the downloaded image before placing it in the local cache.
A cached image is re-verified against the current published manifest before
it is reused.

```sh
bash scripts/pull-ubuntu-26.04-cloud-image.sh x86_64
bash scripts/pull-ubuntu-26.04-cloud-image.sh aarch64
```

The cache defaults to `$XDG_CACHE_HOME/vectolith-vm/ubuntu-26.04`, or
`$HOME/.cache/vectolith-vm/ubuntu-26.04`. Override it with
`VECTOLITH_VM_IMAGE_CACHE`.

Register the verified image with the daemon's managed-image catalog. The
catalog records its digest and re-verifies the backing image before each
provisioning operation:

```sh
IMAGE="$(bash scripts/pull-ubuntu-26.04-cloud-image.sh x86_64 | tail -n 1)"
vectolith-vm register-image --reference ubuntu-26.04-x86_64 --guest-os linux --path "$IMAGE" --data-dir /var/lib/vectolith-vm

IMAGE="$(bash scripts/pull-ubuntu-26.04-cloud-image.sh aarch64 | tail -n 1)"
vectolith-vm register-image --reference ubuntu-26.04-aarch64 --guest-os linux --path "$IMAGE" --data-dir /var/lib/vectolith-vm
```

Install host packages for the architecture you are running:

**Ubuntu/Debian x86_64**

```sh
sudo apt-get update
sudo apt-get install qemu-system-x86 qemu-utils ovmf genisoimage openssh-client curl
```

**Ubuntu/Debian AArch64**

```sh
sudo apt-get update
sudo apt-get install qemu-system-arm qemu-utils qemu-efi-aarch64 genisoimage openssh-client curl
```

The host and guest architectures must match. x86_64 uses Q35 and OVMF;
AArch64 uses `virt` and AAVMF. The runtime refuses to start if the matching
QEMU binary, firmware, or usable KVM device is missing. It does not fall back
to TCG.

The generated NoCloud seed creates the dedicated `runner` account, installs
the configured SSH public key, and enables first-boot root filesystem growth.
A TOML VM configuration may set
`cloud_init.user_data_file = "/absolute/path/to/user-data"` to replace the
generated user-data with a complete `#cloud-config` file. This is a full
replacement: include `growpart` and `resize_rootfs` settings yourself if the
custom image needs first-boot disk expansion. Keep private keys outside the
seed; only public keys belong in cloud-init user-data.

For an assembled command without starting a guest:

```sh
vectolith-vm start configs/linux.toml \
  --qmp-socket /run/user/1000/vectolith/example.sock \
  --pidfile /run/user/1000/vectolith/example.pid \
  --dry-run
```

The output is the command assembled by the runtime code path. It is not a
captured execution trace and does not prove that the host can boot the guest.

**Verification status:** these are documented procedures, not captured test
results. No local Cargo command was run as part of this implementation:
`cargo fmt --all -- --check`, `cargo check --workspace --locked`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`,
`cargo test --workspace --locked`, and `cargo build --workspace --locked`
remain unverified here because no local Rust toolchain/build was available.
The observed GitHub Actions attempt also had no assigned runner and executed no
job steps, so it is not build or test evidence. The README's package-install,
image-download, dry-run and guest-start commands
were not executed. Neither x86_64 nor AArch64 guest boot was tested: the target
host has no usable `/dev/kvm` and neither architecture's QEMU system binary is
available on its PATH. Cloud-init seed generation and first-boot account/root
resize behavior were not boot-tested for the same reason. The QEMU user-NAT
HTTPS probe to `api.github.com` and SSH login were not run because no guest
was booted. `vmctl resize` was not exercised against a disposable QCOW2 test
disk. These limitations do not change the code path's KVM-only refusal behavior.
Run the AArch64 form only on an AArch64 host. Create its overlay from the
matching ARM64 base image first:

```sh
BASE_IMAGE="$(bash scripts/pull-ubuntu-26.04-cloud-image.sh aarch64 | tail -n 1)"
sudo mkdir -p /var/lib/vectolith/vms
sudo chown "$USER":"$USER" /var/lib/vectolith/vms
vectolith-vm create-overlay "$BASE_IMAGE" /var/lib/vectolith/vms/linux-aarch64.qcow2 40
```

Then preview its QEMU command:

```sh
vectolith-vm start configs/linux-aarch64.toml \
  --qmp-socket /run/user/1000/vectolith/arm-example.sock \
  --pidfile /run/user/1000/vectolith/arm-example.pid \
  --dry-run
```

These previews are generated by the shared runtime QEMU argument builder;
they are not captured output from a QEMU process. Neither architecture's guest
boot has been verified on the real target host by this documentation change.

## Networking

The default `user` mode uses QEMU user-mode NAT and supports outbound guest
network access, including HTTPS destinations such as `api.github.com`, plus
optional loopback-only SSH port forwarding. The `none` mode disables guest
networking.

For a host-managed bridge, create and attach a TAP interface before starting
the VM. The bridge itself must already be configured with the desired uplink
and network policy:

```sh
sudo ip tuntap add dev vmtap0 mode tap user "$USER"
sudo ip link set dev vmtap0 master br0
sudo ip link set dev vmtap0 up
```

Then configure the VM:

```toml
[network]
mode = "tap"
tap_interface = "vmtap0"
```

TAP mode does not use QEMU hostfwd; connect to the guest through the bridge's
network. The daemon does not create bridges or TAP devices and does not change
host firewall policy.

## Storage management

Create a bootable QCOW2 overlay from the verified cloud image, and use
`create-disk` for empty data disks:

```sh
BASE_IMAGE="$(bash scripts/pull-ubuntu-26.04-cloud-image.sh x86_64 | tail -n 1)"
sudo mkdir -p /var/lib/vectolith/vms
sudo chown "$USER":"$USER" /var/lib/vectolith/vms
vectolith-vm create-overlay "$BASE_IMAGE" /var/lib/vectolith/vms/linux.qcow2 40
vectolith-vm create-disk /var/lib/vectolith/vms/data.qcow2 40
vectolith-vm inspect-disk /var/lib/vectolith/vms/linux.qcow2
```

The helper stores the published digest beside the cached image. `create-overlay`
requires that digest, records the backing path and hash, and runtime startup
rechecks both before boot. The overlay keeps the official cloud image as its
backing file and writes guest changes to a separate QCOW2 file. The base image
is not modified. Disk creation
refuses to overwrite an existing path. The storage crate invokes `qemu-img`
directly and exposes backend-independent disk metadata to the rest of the
workspace. It also supports read-only consistency checks and internal QCOW2
snapshot operations:

```sh
vectolith-vm check-disk /var/lib/vectolith/vms/linux.qcow2
vectolith-vm snapshot-create /var/lib/vectolith/vms/linux.qcow2 before-upgrade
vectolith-vm snapshot-create /var/lib/vectolith/vms/linux.qcow2 before-upgrade --registry /path/to/registry.json
vectolith-vm snapshot-list /var/lib/vectolith/vms/linux.qcow2
vectolith-vm snapshot-restore /var/lib/vectolith/vms/linux.qcow2 before-upgrade
vectolith-vm snapshot-delete /var/lib/vectolith/vms/linux.qcow2 before-upgrade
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

Use the bootable overlay at the path configured in `configs/linux.toml`, then
validate, register and start the VM:

```sh
vectolith-vm validate configs/linux.toml
vectolith-vm create configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm start configs/linux.toml --qmp-socket /run/user/1000/vectolith/example.sock --pidfile /run/user/1000/vectolith/example.pid
vectolith-vm status /run/user/1000/vectolith/example.sock
vectolith-vm ssh /run/user/1000/vectolith/example.sock
vectolith-vm logs /run/user/1000/vectolith/example.sock
vectolith-vm stop /run/user/1000/vectolith/example.sock --timeout-secs 120
vectolith-vm resize /run/user/1000/vectolith/example.sock 80
```

`status` reports host architecture, resolved emulator, machine type, UEFI
code and variable-store paths, disk path, KVM availability, whether KVM is active for the running VM, and QMP status.
`resize` grows a stopped local QCOW2 disk only; it does not update tenant
volume-capacity records and must not be used on daemon-managed volume-backed
instances. The guest filesystem may require an in-guest `growpart`/filesystem
resize after the next boot. The generated first-boot cloud-init configuration
enables root filesystem growth on initial boot. Use `force-stop` only for an explicitly forced power-off; it can cause
guest data loss.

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
The daemon runs on x86_64 and AArch64 Linux hosts when the matching QEMU
binary, UEFI firmware and usable `/dev/kvm` are available. It refuses startup
when KVM is missing or inaccessible; TCG software emulation is not used. The contract is documented in [HTTP API](docs/http-api.md) and
[openapi.yaml](openapi.yaml), with a dependency-free Python client under
`examples/python`.

Still outstanding: robust ongoing daemon supervision, safe shutdown
verification, storage lifecycle management, network isolation, device policy,
TPM provisioning, resource accounting, full guest image/boot integration tests,
and end-to-end verification on both x86_64 and AArch64 KVM hosts.


## Base image

The GPU base image is mirrored into this account so pulls are ours.

- Mirror: ghcr.io/vectolith/ash-prime-base:v9
- Source: gcr.io/kaggle-gpu-images/python@sha256:fc720c15545eb096a510e1f085b17fc118387a007599424d953a4f327b71cacf, pinned in [scripts/pull-base-image.sh](scripts/pull-base-image.sh). The source tag is never followed, so the mirror cannot drift between runs; re-pin deliberately by editing PIN_DIGEST.
- Digest check: before the copy the registry must serve exactly the pinned manifest, and after the copy the mirror is re-hashed and compared to it. Any mismatch exits non-zero.
- Requires GH_TOKEN with write:packages in the environment. Never commit it.
- Layers stream registry to registry, so no local disk is consumed.

    export GH_TOKEN=...
    ./scripts/pull-base-image.sh
