# HTTP API

The daemon \`vectolith-vmd\` exposes the integration contract for applications.
Every tenant route is authenticated with an application API key. The key is
issued with \`vectolith-vm register-api-key\` and identifies one integrating
application; a key can never see another application's tenants, instances or
operations.

Base URL: \`VECTOLITH_VM_LISTEN\` (default \`http://127.0.0.1:8080\`).

## Authentication

\`\`\`
x-api-key: <application api key>
\`\`\`

Missing key: \`401 missing_api_key\`. Unknown or revoked key: \`401 invalid_api_key\`.
Disabled application: \`403 application_disabled\`.

## Health

| Method | Path | Notes |
| --- | --- | --- |
| GET | /health/live | liveness only, never depends on host state |
| GET | /health/ready | 200 when reconciliation finished and the host profile is usable, else 503 |

\`\`\`json
{"status":"ready","service":"vectolith-vm","unresolved_recovery_items":0,"acceleration":"kvm"}
\`\`\`

\`acceleration\` is always \`kvm\`. Readiness remains blocked unless the host has a
usable \`/dev/kvm\`, the architecture-matched QEMU binary, and matching UEFI
firmware. TCG software emulation is disabled; there is no automatic fallback.

## Workspace volumes

Workspace volumes are persistent qcow2 overlays created from a registered managed image. Every volume endpoint is scoped to the authenticated application and tenant.

| Method | Path | Notes |
| --- | --- | --- |
| POST | /v1/volumes | Create a volume using an idempotency key, image reference and byte capacity |
| GET | /v1/tenants/{external_subject}/volumes | List the tenant's volumes |
| GET | /v1/tenants/{external_subject}/volumes/{volume_id} | Read one tenant-owned volume, including after daemon restart |
| DELETE | /v1/tenants/{external_subject}/volumes/{volume_id} | Delete a detached volume; attached volumes return 409 |

Create request:

```json
{
  "external_subject": "acct_123",
  "idempotency_key": "workspace-2026-12-29-0001",
  "image_reference": "ubuntu-resolute",
  "capacity_bytes": 8589934592
}
```

A volume ID that does not exist or belongs to another application or tenant returns `404 volume_not_found`. Reusing an idempotency key with a different image or capacity returns `409 idempotency_conflict`.

## Provision an instance

\`POST /v1/instances\`

\`\`\`json
{
  "external_subject": "acct_123",
  "idempotency_key": "prov-2026-12-05-0001",
  "spec": {
    "guest_os": "linux",
    "resources": {
      "vcpus": 2,
      "memory_mib": 2048,
      "disk_capacity_bytes": 21474836480
    }
  }
}
\`\`\`

Returns \`202 Accepted\` with the instance (state \`provisioning\`) and the durable
operation created for it:

\`\`\`json
{
  "instance": {"id": "...", "state": "provisioning", "spec": {...}, "...": "..."},
  "operation": {"id": "...", "kind": "provision_instance", "status": "accepted", "...": "..."}
}
\`\`\`

A repeated request with the same \`idempotency_key\` and an identical spec
returns the same instance. Reusing the key with a different spec is
\`422 invalid_request\`.

## Read state

| Method | Path | Notes |
| --- | --- | --- |
| GET | /v1/tenants/{external_subject}/instances | every instance of the tenant, newest first |
| GET | /v1/tenants/{external_subject}/instances/{instance_id} | one instance |
| GET | /v1/tenants/{external_subject}/instances/{instance_id}/operations | operations for that instance |
| GET | /v1/tenants/{external_subject}/operations | recent operations of the tenant |
| GET | /v1/tenants/{external_subject}/operations/{operation_id} | one operation |

Instance states follow the durable state machine: \`provisioning\`, \`starting\`,
\`ready\`, \`busy\`, \`stopping\`, \`stopped\`, \`recovering\`, \`failed\`,
\`deleting\`, \`deleted\`. An accepted operation is not a running instance: poll
the operation and the instance until the operation is \`succeeded\` and the
instance is \`ready\`.

## Errors

\`\`\`json
{"error":"instance_not_found"}
\`\`\`

| Status | error | Meaning |
| --- | --- | --- |
| 401 | missing_api_key / invalid_api_key | authentication required or failed |
| 403 | application_disabled | application or tenant disabled |
| 404 | tenant_not_found / instance_not_found / operation_not_found | not visible to this key |
| 422 | invalid_request / unsupported_guest_os | rejected payload |
| 503 | service_not_ready | daemon started but reconciliation or host preflight is unresolved |
| 500 | internal_error | persisted state or storage failure |

## Client

\`examples/python/vectl_client.py\` is a dependency-free client for this
contract. \`examples/python/e2e_provision.py\` provisions a tenant, waits for
readiness and prints the instance and operation state.
