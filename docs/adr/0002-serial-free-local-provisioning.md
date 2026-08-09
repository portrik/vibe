---
status: accepted
---

# Provision nocloud images without serial

Viber continues to download the official Debian nocloud image and provision it locally, but no longer logs in or types scripts through a serial console. On first use Viber constructs a purpose-built maintenance initramfs from pinned, verified Debian kernel/modules and BusyBox inputs; a transient Maintenance VM injects only a stable Guest Launcher, after which the target boots normally and executes Viber's host-supplied provisioning entrypoint as a live system.

## Consequences

Serial devices and the recovery console are removed. Existing pre-SSH templates and instance disks are incompatible and must be manually recreated. Provisioning gains a two-boot bootstrap path, cached maintenance artifacts, a versioned read-only control share, and a separate writable status share; repair is offline and maintenance-based rather than interactive.
