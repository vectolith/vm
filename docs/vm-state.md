# VM state registry

The initial registry is a local JSON document managed by `vm-state`.

## Guarantees

- VM records are keyed by stable UUID.
- Lifecycle transitions are validated rather than accepting arbitrary status changes.
- Writes are staged to a temporary file, synced, and atomically renamed.
- The registry is re-read before each mutation so a new CLI invocation sees prior state.
- A malformed or unsupported registry is reported; it is never silently reset.

## Current limitations

- The registry is intended for one local writer at a time.
- It is not a database or a daemon coordination protocol.
- Process liveness is not reconciled after host or engine restart yet.
- A graceful shutdown request records `stopping`; a future supervisor must verify process exit before recording `stopped`.
- Registry migration beyond schema version 1 is not implemented.

These limitations are explicit so the registry is not mistaken for production-grade
crash recovery or multi-user VM orchestration.
