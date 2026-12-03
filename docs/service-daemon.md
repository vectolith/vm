# VECTOLITH VM service daemon

The `vmd` workspace application provides the first long-running HTTP service
process. Its binary is `vectolith-vmd`.

## Startup sequence

The daemon performs these steps in order:

1. Resolve the data directory and state-file paths.
2. Open the legacy runtime registry and SQLite tenancy store.
3. Run `vm_runtime::startup::reconcile_before_ready`.
4. Bind the HTTP listener only after reconciliation has completed.
5. Construct the authenticated tenant API.
6. Serve liveness, readiness, and tenant-scoped API endpoints.

A reconciliation error aborts startup. An ambiguous recovery result does not
abort the process, but readiness remains blocked and the readiness endpoint
returns HTTP 503. The HTTP listener still serves health checks and tenant-scoped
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

The process needs write access to the data directory and access to the QEMU
processes and QMP sockets represented in its registry. Use a dedicated service
account and protect the state directory from other local users.

The default listener is loopback-only. Binding to a non-loopback interface must wait until TLS termination, network
policy, rate limiting, credential bootstrap, and operational access controls
are deployed. Do not expose the daemon directly to an untrusted network.

## Health endpoints

- `GET /health/live` returns HTTP 200 while the HTTP process is serving.
- `GET /health/ready` returns HTTP 200 when startup reconciliation has no
  unresolved items.
- `GET /health/ready` returns HTTP 503 when recovery is ambiguous. Its JSON
  response includes the unresolved recovery-item count.

These endpoints are operational signals, not tenant-facing API contracts.
The readiness value is established during startup and is not a live recovery
controller.

## Current boundary

The daemon implements application API-key authentication, readiness-gated
tenant-scoped logical instance creation, and tenant-scoped instance/operation
reads. The tenancy store supports durable, exclusive worker leases for accepted
provisioning operations, including expiry-based reclaim, owner-checked lease
renewal, release only while the current owner's lease remains valid, and atomic
completion that updates the instance and operation together. Completion is
restricted to the active lease owner and a non-expired claim. Stale workers
cannot renew, release, or complete expired claims. No background worker consumes
those claims yet, so provisioning
is not executed. The daemon also does not expose workload execution, deliver
events, issue credentials over HTTP, or provide dynamic readiness transitions.
It is not yet a remotely deployable virtualization control plane.


## Authenticated tenant provisioning

POST /v1/instances provisions a logical instance for an external account belonging to the application identified by the supplied API key. Requests use the x-api-key header and a JSON body containing external_subject, idempotency_key, and spec (an InstanceSpec). The daemon resolves the external subject only within the authenticated application, validates the instance specification through the tenancy store, and returns HTTP 202 with the instance and durable provisioning operation.

The endpoint rejects missing or invalid credentials, empty subject/idempotency values, cross-application tenant lookups, and idempotency-key reuse with a different specification. Request bodies are limited to 64 KiB. API keys must be sent over TLS; the daemon still defaults to loopback and does not itself terminate TLS. Do not expose the listener publicly until TLS termination, network policy, rate limiting, credential bootstrap, and operational controls are deployed.


## Tenant-scoped read endpoints

- `GET /v1/tenants/{external_subject}/instances/{instance_id}` returns an instance only when the API key's application owns the external subject and the instance belongs to that tenant.
- `GET /v1/tenants/{external_subject}/operations/{operation_id}` applies the same application and tenant scope before returning the durable operation.

Both endpoints require `x-api-key`. Unknown identifiers and cross-tenant access are reported as not found, avoiding disclosure of records outside the authenticated application. UUIDs are required for instance and operation identifiers.
