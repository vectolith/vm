# NEXORA tenant API contract

This document describes the currently implemented tenant-facing API surface of the NEXORA service foundation. The daemon remains loopback-bound by default; do not expose it to an untrusted network without a separately deployed TLS termination layer, network policy, rate limiting, credential bootstrap, and operational access controls.

## Authentication

Every tenant API request uses an application API key in the `x-api-key` header. Keys are high-entropy opaque credentials; only SHA-256 digests are stored. Never send a key over plaintext HTTP or place it in a URL, source control, logs, or telemetry.

## Health

- `GET /health/live` — process liveness; does not prove that VM provisioning is available.
- `GET /health/ready` — host preflight and startup-reconciliation readiness. A blocked service returns HTTP 503.

Health routes are operational endpoints and do not require a tenant API key.

## Create an instance

`POST /v1/instances`

Headers:
- `x-api-key: <application-api-key>`
- `content-type: application/json`

Body:
```json
{
  "external_subject": "account-123",
  "idempotency_key": "provision-request-0001",
  "spec": {
    "profile": "small",
    "resources": {
      "vcpus": 2,
      "memory_mib": 2048,
      "disk_capacity_bytes": 21474836480
    },
    "guest_os": "linux",
    "image_reference": "linux:stable-x86_64"
  }
}
```

Returns HTTP 202 with the logical instance and its durable provisioning operation. HTTP 202 means accepted, not ready. Poll the operation or instance resource for the resulting state. Repeating the same idempotency key with the same tenant and specification returns the original instance; reusing it with a different specification is rejected.

## List instances for a tenant

`GET /v1/tenants/{external_subject}/instances?limit=50`

Returns a JSON array of instances belonging to the authenticated application and the resolved external subject. The optional limit defaults to 50 and must be between 1 and 100. Results are newest-first. The endpoint is tenant-scoped in the database query as well as at the HTTP authorization boundary. Cursor pagination is not yet implemented.

## Get an instance

`GET /v1/tenants/{external_subject}/instances/{instance_id}`

Returns an instance only when its application and tenant ownership match the authenticated application and external subject. UUID identifiers are required. Unknown and out-of-scope resources are reported as not found.

## Get a provisioning operation

`GET /v1/tenants/{external_subject}/operations/{operation_id}`

Returns a durable provisioning operation after the same application and tenant ownership checks.

## Error behavior

Errors use a JSON object with an `error` code. Current classes include:
- HTTP 401: missing or invalid API key
- HTTP 403: disabled application or tenant
- HTTP 404: unknown or out-of-scope tenant, instance, or operation
- HTTP 422: invalid request, unsupported guest OS, invalid list limit, or idempotency conflict
- HTTP 503: service not ready for provisioning

The service does not yet expose instance start/stop/delete, execution, network, managed-volume, snapshot, usage, credential-issuance, webhook, or event-stream endpoints. Those must be implemented with durable operation semantics before the console advertises them as available.
