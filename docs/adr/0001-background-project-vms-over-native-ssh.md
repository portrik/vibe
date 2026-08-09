---
status: accepted
---

# Run background Project VMs behind native SSH

A Project VM is owned by a per-project background supervisor and outlives every individual Connection. Viber publishes a trusted host-only OpenSSH target; standard SSH clients connect through a loopback listener proxied over Apple virtio-vsock to key-only root SSH in the guest. This replaces normal serial login and keeps lifecycle explicit through start, stop, restart, status, logs, and plan operations.

## Consequences

The supervisor must own immutable Active Configuration, reject explicitly requested changes with a diff, keep credentials and control state outside the guest-writable Project tree, and shut down gracefully before forcing a stop. Run-mode terminal automation and environment injection are removed; interactive shells begin in the Project, while noninteractive SSH and subsystem behavior remains standard.
