# Application API credentials

VECTOLITH VM authenticates integrating applications with opaque, high-entropy
API keys. The tenancy store persists only a SHA-256 digest of each key; raw
credentials are never written to the database by the credential API.

## Credential requirements

- Generate keys with a cryptographically secure random-number generator.
- Use at least 256 bits of random entropy. A 32-byte random value encoded as
  hexadecimal or base64url is suitable.
- Deliver the raw key to the integrating application through a secure,
  one-time provisioning channel.
- Do not place keys in source control, URLs, logs, crash reports, or telemetry.
- Use TLS for every remote request carrying an API key.
- Rotate credentials after suspected exposure and remove old credentials.

The store API exposes `register_api_key(application_id, api_key)`,
`authenticate_application(api_key)`, and `revoke_api_key(application_id, api_key)`.
Registration requires an existing, enabled application. Authentication returns
only the owning application ID and rejects unknown credentials and disabled
applications. Revocation deletes the digest only when it belongs to the supplied
application; repeated revocation returns `false`.

The credential implementation does not yet provide an HTTP issuance endpoint,
key labels, expiry metadata, last-used tracking, rate-limiting, or automated
rotation. Credential provisioning and revocation currently require a trusted
administrative caller of the store API. The SHA-256 digest design relies on keys
being cryptographically random and high entropy; it is not suitable for
human-chosen passwords.

## Database migration

Schema version 4 adds `application_credentials`, keyed by the credential
digest and linked to an application. Schema version 5 adds an index for
application-scoped external-subject lookup. Existing application and tenant
records are preserved by the migrations.
