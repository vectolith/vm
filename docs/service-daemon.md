# VECTOLITH VM service daemon

The `vmd` workspace application provides the first long-running HTTP service
process. Its binary is `vectolith-vmd`.

## Startup sequence

The daemon performs these steps in order:

1. Resolve the data directory and state-file paths.
2. Open the legacy runtime registry and SQLite tenancy store.
3. Preflight the KVM device and API version, QEMU system binary, qemu-img binary, private disk/runtime directories, delegated cgroup v2 controllers, and host CPU/memory/disk capacity.
4. Run `vm_runtime::startup::reconcile_before_ready`.
5. Construct the authenticated tenant API.
6. Start the provisioning worker only when host preflight and startup reconciliation are clear.
7. Bind the HTTP listener and serve liveness, readiness, and tenant-scoped API endpoints.

A reconciliation error aborts startup. A failed host preflight or ambiguous
recovery result does not abort the process, but readiness remains blocked and
the readiness endpoint returns HTTP 503. The unresolved count includes one
host-preflight blocker when host prerequisites are unavailable. The HTTP listener still serves health checks and tenant-scoped
read endpoints while blocked. Instance creation is rejected with HTTP 503 and
error code `service_not_ready` until startup recovery has completed without
unresolved items. Readiness is established once at startup; this is not a live
recovery controller.

## Configuration

| Environment variable | Default | Purpose |
| --- | --- | --- |
| `VECTOLITH_VM_DATA_DIR` | `/var/lib/vectolith-vm` | Default directory for service state |
| `VECTOLITH_VM_REGISTRY` | `$VECTOLITH_VM_DATA_DIR/registry.json` | Runtime VM registry |
| `VECTOLITH_VM_DATABASE` | `$VECTOLITH_VM_DATA_DIR/tenancy.sqlite3` | Tenant and logical-instance database |
| `VECTOLITH_VM_LISTEN` | `127.0.0.1:8080` | HTTP listen address |
| `VECTOLITH_VM_CGROUP_ROOT` | Required; no default | Service-owned delegated cgroup v2 subtree with cpu, memory, and pids controllers enabled |

The data directory itself must be an absolute directory owned by the daemon
effective user with no group/other permissions; the daemon refuses an unsafe
root. A non-blocking `flock` on `daemon.lock` enforces one daemon process per
data directory, protecting the single-writer JSON runtime registry. Registry
and database overrides must be absolute direct children of that directory. The process also needs access to the QEMU processes and QMP sockets
represented in its registry. The daemon creates
`disks/` and `runtime/` beneath the data directory as private mode-0700
directories owned by its effective user. The managed disk and runtime root
helpers reject symlink roots, non-directories, group/other permissions, and
roots owned by a different effective user. Use a dedicated service account and
keep untrusted workloads out of that account.

The default listener is loopback-only. Binding to a non-loopback interface must wait until TLS termination, network
policy, rate limiting, credential bootstrap, and operational access controls
are deployed. Do not expose the daemon directly to an untrusted network.

## Health endpoints

- `GET /health/live` returns HTTP 200 while the HTTP process is serving.
- `GET /health/ready` returns HTTP 200 when host preflight and startup reconciliation have no
  unresolved items.
- `GET /health/ready` returns HTTP 503 when recovery is ambiguous. Its JSON
  response includes the unresolved recovery-item count.

These endpoints are operational signals, not tenant-facing API contracts.
The readiness value is established during startup and is not a live recovery
controller.

## Current boundary

The daemon implements application API-key authentication, readiness-gated
tenant-scoped instance creation, tenant-scoped instance/operation reads, and a
background provisioning worker. The worker claims durable operations with an
exclusive lease, renews the lease while provisioning, resolves the managed
image reference, reserves a tenant instance disk, creates or safely adopts a
QCOW2 overlay only after backing-chain and capacity verification, starts QEMU
through the runtime layer inside a per-instance cgroup v2 subtree, applies CPU, memory, and process-count limits, and verifies QMP guest status. It atomically commits
the runtime binding, Ready logical-instance state, and operation success in
one SQLite transaction. The final commit rechecks that the application and
tenant remain enabled and that the worker still owns the unexpired lease.
Disk journal transitions and the Provisioning-to-Starting transition are also
checked against that lease. Interrupted overlay creation is reconciled conservatively: an existing
file is adopted only when its format, backing image, and virtual capacity match;
an ambiguous or mismatched target is not overwritten or deleted.

This is the first executable provisioning path, not a production acceptance
claim. The worker targets the native Linux host architecture (x86_64 or AArch64),
uses the matching QEMU binary and UEFI firmware pair, and requires usable KVM
through `/dev/kvm`. It uses durable aggregate CPU/memory/virtual-disk admission
reservations derived from a startup host-capacity snapshot. Those reservations
are admission controls; runtime enforcement is applied separately through the
delegated cgroup v2 hierarchy. The worker configures a memory ceiling matching
the requested memory, a CPU quota matching the requested vCPU count, and a
fixed 4096-process ceiling. Existing cgroups are reused only when empty;
populated cgroups are not reconfigured. The guest NIC currently uses QEMU
user-mode NAT for outbound connectivity; managed bridge policy, network
isolation, and inbound service exposure are not implemented. The daemon does
not yet implement cgroup lifecycle cleanup on instance deletion, I/O
throttling, guest-agent readiness, workload execution/isolation, deletion
cleanup, event delivery, credential issuance, dynamic readiness transitions,
or public-network TLS/rate limiting. Image provenance/signature verification
and complete same-UID filesystem race protection remain outstanding.
End-to-end provisioning and crash-recovery tests on real KVM hosts are still
required before production deployment.


## Authenticated tenant provisioning

POST /v1/instances provisions a logical instance for an external account belonging to the application identified by the supplied API key. Requests use the x-api-key header and a JSON body containing external_subject, idempotency_key, and spec (an InstanceSpec). The daemon resolves the external subject only within the authenticated application, validates the instance specification through the tenancy store, and returns HTTP 202 with the instance and durable provisioning operation.

The endpoint rejects missing or invalid credentials, empty subject/idempotency values, non-Linux guest requests, cross-application tenant lookups, and idempotency-key reuse with a different specification. Linux x86_64 is the only enabled guest target in this backend. Request bodies are limited to 64 KiB. API keys must be sent over TLS; the daemon still defaults to loopback and does not itself terminate TLS. Do not expose the listener publicly until TLS termination, network policy, rate limiting, credential bootstrap, and operational controls are deployed.


## Tenant-scoped read endpoints

- `GET /v1/tenants/{external_subject}/instances/{instance_id}` returns an instance only when the API key's application owns the external subject and the instance belongs to that tenant.
- `GET /v1/tenants/{external_subject}/operations/{operation_id}` applies the same application and tenant scope before returning the durable operation.

Both endpoints require `x-api-key`. Unknown identifiers and cross-tenant access are reported as not found, avoiding disclosure of records outside the authenticated application. UUIDs are required for instance and operation identifiers.

Cgroup identity is persisted in tenancy schema v11 before QEMU is launched. The database stores the canonical delegated root and instance UUID relative path together with the enforced memory, CPU, and PID limits. The binding is immutable and lease-owned. This enables deterministic recovery checks; it does not itself prove that the kernel cgroup exists or that QEMU is still attached. Instances created before this migration have no cgroup binding and must be treated as legacy/unverified until explicitly reconciled.
