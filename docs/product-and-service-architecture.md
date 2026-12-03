# Product and service architecture

## Product definition

VECTOLITH VM is an application-agnostic virtualization service. It provides
isolated, persistent computing environments that integrating applications can
provision for their users. An application account can be assigned one or more
VECTOLITH instances, and authorized agents, models, workers, or application
services can execute workloads inside those instances.

VECTOLITH is infrastructure consumed by other products. It is not tied to
BLUD or any other individual integration. The CLI is an operator and
development client; it is not the product boundary.

The initial host implementation remains Linux x86_64 with KVM/QEMU. VECTOLITH
owns the control plane, instance identity, lifecycle, policy, resource
accounting, storage, and integration contracts. QEMU/KVM is an execution
backend behind those contracts.

## Core tenancy model

The ownership hierarchy is:

```text
VECTOLITH service
  └── integrating application
        └── application tenant / account
              └── VECTOLITH instance(s)
                    ├── persistent disks
                    ├── execution processes
                    ├── network identity and policy
                    └── authorized workload identities
                          ├── agent
                          ├── model
                          └── application worker
```

Every instance is associated with an integrating application and that
application's stable tenant/account identifier. The application identifier
and tenant identifier form the external ownership boundary; an email address,
display name, or model name must not be used as the canonical identity.

An instance belongs to the tenant, not to a particular agent or model.
Multiple authorized workloads may use the same tenant instance, subject to
the instance's execution policy. Workload identities receive scoped
capabilities; they do not receive unrestricted host or hypervisor access.

The service must prevent cross-application and cross-tenant access to instance
metadata, disks, processes, snapshots, network resources, execution results,
and resource usage.

## Product boundaries

### Control plane

The control plane is responsible for:

- Application registration and credentials
- Tenant and instance identity
- Provisioning requests and idempotency
- Instance lifecycle and desired state
- CPU, memory, storage, and network policy
- Authorization and capability issuance
- Resource accounting and usage reporting
- Operation history, audit records, and event delivery
- Recovery and reconciliation

### Execution plane

The execution plane is responsible for:

- Creating and supervising the QEMU process
- KVM-backed guest execution
- Guest-facing devices and firmware configuration
- Disk and snapshot operations
- Virtual networking
- Process and resource isolation
- Health and runtime observations

The control plane communicates with the execution plane through internal
interfaces. Integrating applications must not need direct QMP access, host
paths, QEMU command lines, or root privileges.

### Integration surface

The service is intended to expose stable, versioned interfaces. The planned
integration surface includes:

- A documented HTTP API for language-independent integrations
- A Rust client library built on the same public contract
- Authenticated execution requests for commands and task workloads
- Lifecycle and resource-management operations
- Events and webhooks for asynchronous state changes
- The existing CLI as an administrative client

The public contract must be independent of QEMU-specific implementation
details. Backend-specific fields belong behind explicit capability or
diagnostic interfaces, not in the core tenant/instance model.

## Instance lifecycle

The service should expose a durable state machine rather than requiring
integrators to infer state from process existence.

Target lifecycle states:

- `provisioning`: resources are being reserved and the environment created
- `starting`: the execution backend is being started
- `ready`: the instance is available for authorized execution
- `busy`: one or more accepted workloads are executing, while the instance
  remains available according to concurrency policy
- `stopping`: graceful shutdown is in progress
- `stopped`: the instance is retained but not running
- `recovering`: service reconciliation is restoring a known safe state
- `failed`: an operation failed and requires retry or intervention
- `deleting`: resources are being removed
- `deleted`: a tombstone remains for audit and idempotent request handling

State transitions must be validated and persisted. Long-running operations
must have operation IDs, durable progress, deadlines, cancellation semantics,
and retry-safe behavior. A repeated request with the same idempotency key
must not create duplicate instances or duplicate destructive operations.

The existing CLI lifecycle and JSON registry are an early single-host
foundation. They are not yet a multi-tenant service implementation.

## Instance provisioning contract

An application should be able to request an instance using an application
identity, tenant identity, an approved resource profile, and optional policy
overrides. The service resolves those inputs into an internal VM definition,
reserves capacity, provisions persistent storage, creates the runtime, and
returns a stable instance ID and operation status.

The application should not choose arbitrary host paths, QEMU arguments,
process IDs, QMP sockets, or privileged device mappings.

Provisioning must enforce:

- Application authentication and tenant-scoped authorization
- Per-application and per-tenant quotas
- Host capacity checks and resource reservations
- Allowed guest images and instance profiles
- Storage capacity and allocation policies
- Network isolation and egress policy
- Idempotency and durable operation tracking

A successful API response must distinguish acceptance of a provisioning
operation from an instance that is actually ready.

## Workload execution contract

Agents, models, and application workers are workloads, not VM owners. The
integrating application or its delegated authorization flow grants a workload
a short-lived, scoped execution capability for a specific instance.

The execution interface should support, at minimum:

- Submit a command or task with a stable request ID
- Retrieve operation status and exit result
- Stream or retrieve bounded stdout/stderr
- Upload and download files through controlled channels
- Cancel an executing task
- Enforce execution timeout and resource limits
- Record audit and usage metadata

A model must not receive the host's QMP socket, unrestricted daemon credentials,
or direct access to another tenant's instance. Secrets should be injected
through scoped, time-limited mechanisms and must not be persisted in images
or included in logs by default.

## Storage as a managed service capability

Storage is owned by VECTOLITH and associated with application tenants and
instances. Integrators request logical volumes and policies; they do not
manage QCOW2 files directly.

The storage service must evolve to provide:

- Virtual capacity and physical allocation accounting
- Per-tenant quotas, reservations, and growth limits
- Host free-space monitoring and admission control
- Explicit sparse and preallocation policies
- Discard/TRIM support across the guest and virtual-device layers
- Snapshot lifecycle and space accounting
- Safe clone, backup, restore, and compaction workflows
- Durable operation records and recovery after interruption
- Encryption and deletion policy appropriate to tenant data

Virtual size and actual host allocation must always be reported separately.
A disk's advertised capacity is not evidence that the host has reserved that
amount of physical storage. Compaction and other destructive operations must
be guarded, observable, and recoverable where technically possible.

## Security and isolation requirements

Multi-tenancy is a security boundary, not merely a database field. Before
production exposure, VECTOLITH needs:

- Application-level authentication and tenant-scoped authorization
- Separate service identities for control plane and execution workers
- Least-privilege host service accounts and narrowly scoped privileged helpers
- Per-instance process, filesystem, device, and network isolation
- CPU, memory, disk I/O, process-count, and execution-time limits
- Safe image provenance and update policy
- Secret handling that avoids guest-image and log leakage
- Auditable administrative and tenant operations
- Rate limits and abuse controls
- Secure deletion and tenant offboarding procedures

A QEMU process boundary alone must not be treated as a complete security
architecture. The threat model must include hostile guest workloads and
compromised integration credentials.

## Deployment model and current scope

The first deployment target is a single Linux x86_64 host with KVM/QEMU. The
service architecture should not assume that a tenant is permanently tied to
a particular host, but multi-host scheduling, migration, and distributed
control-plane availability are later capabilities, not current claims.

Linux guests are the initial target. Windows compatibility is a planned
guest target. macOS guests are outside the generic Linux-host backend and
would require compliant Apple hardware and applicable licensing.

## Implementation sequence

1. **Domain model:** define application, tenant, instance, workload identity,
   resource profile, operation, and audit entities with stable identifiers.
2. **Durable control-plane state:** replace the single-writer JSON registry
   with transactional persistence, schema migrations, operation records,
   and exclusive instance ownership.
3. **Service runtime:** create a long-running daemon that owns VM lifecycle,
   process supervision, reconciliation, and recovery. The CLI becomes a client.
4. **Authorization boundary:** introduce application credentials, tenant
   isolation, scoped workload capabilities, and audit records before exposing
   remote execution.
5. **Versioned API:** publish lifecycle, provisioning, execution, storage,
   and event contracts; implement the Rust SDK against those contracts.
6. **Resource and storage management:** add admission control, quotas,
   reservations, physical capacity accounting, and safe storage policies.
7. **Execution service:** add bounded command/task execution, file transfer,
   cancellation, output capture, and workload-level accounting.
8. **Hardening:** validate isolation, recovery, hostile-input handling,
   operational observability, and real guest behavior on supported hosts.

No CI is part of this plan. Verification is performed through deliberate
manual checks and recorded test evidence.

## Non-goals

- Being a BLUD-specific execution backend or containing product-specific
  assumptions for any one integrating application
- Exposing QEMU/QMP as the public integration API
- Requiring integrating applications to understand host infrastructure
- Claiming production-grade multi-tenancy before isolation and authorization
  controls are implemented and tested
- Becoming a full public cloud platform in the initial release
