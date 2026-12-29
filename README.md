# VECTOLITH VM

VECTOLITH VM is a virtualization service for Linux hosts. Its runtime backend is
KVM/QEMU. VECTOLITH owns VM configuration, validation, lifecycle orchestration,
storage, resource enforcement and the tenant HTTP API. Applications register
tenants through the daemon and provision isolated instances for their users;
the native `vectolith-vm` CLI is an administrative and development client.

- Linux x86_64 or AArch64 host with usable `/dev/kvm` (KVM is required; there is
  no TCG fallback)
- Architecture-matched QEMU (`qemu-system-x86_64` or `qemu-system-aarch64`),
  matching UEFI firmware, `qemu-img` and `genisoimage`
- QMP over a Unix-domain socket for machine control
- Per-instance cgroup v2 limits (`cpu`, `memory`, `pids`) under a delegated
  subtree
- Versioned HTTP API documented in [docs/http-api.md](docs/http-api.md) and
  [openapi.yaml](openapi.yaml)

The `ubuntu-tcg-devbox.sh` script is an optional local developer utility. It is
not used by the daemon or runtime and is not a substitute for KVM tests.

## Build and test

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

## Host packages

```sh
# Ubuntu/Debian x86_64
sudo apt-get install qemu-system-x86 qemu-utils ovmf genisoimage openssh-client curl

# Ubuntu/Debian AArch64
sudo apt-get install qemu-system-arm qemu-utils qemu-efi-aarch64 genisoimage openssh-client curl
```

## Guest image

Download and verify the Ubuntu 26.04 cloud image for the host architecture:

```sh
bash scripts/pull-ubuntu-26.04-cloud-image.sh x86_64
```

The cache defaults to `$XDG_CACHE_HOME/vectolith-vm/ubuntu-26.04`, or
`$HOME/.cache/vectolith-vm/ubuntu-26.04`. Override it with
`VECTOLITH_VM_IMAGE_CACHE`.

## Run the daemon

The daemon needs a delegated cgroup v2 subtree with `cpu`, `memory` and `pids`
enabled, and it must itself run inside a leaf of that subtree.

```sh
export VECTOLITH_VM_DATA_DIR=/var/lib/vectolith-vm
export VECTOLITH_VM_CGROUP_ROOT=/sys/fs/cgroup/vectolith-vm
export VECTOLITH_VM_LISTEN=127.0.0.1:8080

# Register an application, a tenant, an API key and a managed image:
target/debug/vectolith-vm register-application --name myapp --external-key myapp-key --data-dir "$VECTOLITH_VM_DATA_DIR"
target/debug/vectolith-vm register-tenant --application-id <application_id> --subject user-1 --data-dir "$VECTOLITH_VM_DATA_DIR"
target/debug/vectolith-vm register-api-key --application-id <application_id> --data-dir "$VECTOLITH_VM_DATA_DIR"
target/debug/vectolith-vm register-image --reference ubuntu-26.04-x86_64 --guest-os linux --path <image.qcow2> --data-dir "$VECTOLITH_VM_DATA_DIR"

# Start the daemon:
target/debug/vectolith-vmd
```

Health endpoints: `GET /health/live` and `GET /health/ready`.

## End-to-end test

`e2e.sh` runs the full customer-visible lifecycle against a real daemon and
guest: create volume and instance, wait for ready, SSH in, write a file, stop,
restart the daemon, start again, verify the workspace and cgroup, then delete.

```sh
export VECTOLITH_VM_E2E_IMAGE=/path/to/ubuntu-26.04-server-cloudimg-amd64.img
./e2e.sh
```

## Project status

Early development service, not production-ready. Still outstanding: safe daemon
shutdown and host supervision, network isolation for the daemon (it currently
uses QEMU user NAT), device policy, TPM provisioning, full resource accounting
and cgroup-backed telemetry, AArch64 KVM coverage and production hardening. The
daemon API is loopback-only and single-host by design.
