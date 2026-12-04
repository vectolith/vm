# Security

## Reporting

Report suspected vulnerabilities privately to the repository owner rather than
in a public issue.

## Scope and current posture

This project runs virtual machines on the local host. It is not a security
boundary in the sense a hardened hypervisor is, and it has not been audited.

- QEMU is started as a host process with a QMP socket restricted to the
  configured run directory.
- cgroup v2 limits bound CPU, memory and disk requests, but the limits are
  resource controls, not isolation guarantees.
- The dev box script generates an SSH key if one is absent and forwards guest
  SSH to `127.0.0.1` only. The guest user is provisioned by cloud-init with
  that key.
- The base cloud image is checksum-verified before use and never modified;
  overlays are disposable.

There are currently 8 `unsafe` blocks in the runtime, all related to host
process and cgroup interaction. They have not been formally audited.
