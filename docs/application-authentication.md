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

The current store API exposes `register_api_key(application_id, api_key)`
and `authenticate_application(api_key)`. Registration requires an existing,
enabled application. Authentication returns only the owning application ID
and rejects unknown credentials and disabled applications.

The current credential implementation does not yet provide an HTTP issuance
or revocation endpoint, key labels, expiry metadata, last-used tracking,
rate-limiting, or automated rotation. Those controls must be implemented
before broad external deployment. The SHA-256 digest design relies on keys
being cryptographically random and high entropy; it is not suitable for
human-chosen passwords.

## Database migration

Schema version 4 adds `application_credentials`, keyed by the credential
digest and linked to an application. Existing application and tenant records
are preserved by the migration.
