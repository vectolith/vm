# VECTOLITH VM service daemon

The `vmd` workspace application provides the first long-running HTTP service
process. Its binary is `vectolith-vmd`.

## Startup sequence

The daemon performs these steps in order:

1. Resolve the data directory and state-file paths.
2. Open the legacy runtime registry and SQLite tenancy store.
3. Run `vm_runtime::startup::reconcile_before_ready`.
4. Bind the HTTP listener only after reconciliation has completed.
5. Serve liveness and readiness endpoints.

A reconciliation error aborts startup. An ambiguous recovery result does not
abort the process, but readiness remains blocked and the readiness endpoint
returns HTTP 503. No provisioning or workload-execution routes are exposed by
this initial daemon.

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

The default listener is loopback-only. Binding to a non-loopback interface
must wait until authenticated API middleware, TLS termination policy, request
limits, and operational access controls are deployed. Do not expose this
initial health-only daemon directly to an untrusted network.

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

The daemon does not yet implement application authentication, tenant API
routes, instance provisioning, workload execution, event delivery, or dynamic
readiness transitions. Those capabilities must be added before the service is
used as a remotely accessible virtualization control plane.


## Authenticated tenant provisioning

POST /v1/instances provisions a logical instance for an external account belonging to the application identified by the supplied API key. Requests use the x-api-key header and a JSON body containing external_subject, idempotency_key, and spec (an InstanceSpec). The daemon resolves the external subject only within the authenticated application, validates the instance specification through the tenancy store, and returns HTTP 202 with the instance and durable provisioning operation.

The endpoint rejects missing or invalid credentials, empty subject/idempotency values, cross-application tenant lookups, and idempotency-key reuse with a different specification. Request bodies are limited to 64 KiB. API keys must be sent over TLS; the daemon still defaults to loopback and does not itself terminate TLS. Do not expose the listener publicly until TLS termination, network policy, rate limiting, credential bootstrap, and operational controls are deployed.
