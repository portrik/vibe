# Native SSH cutover validation status

The native SSH/background Project VM implementation is now wired through the
CLI, per-Project supervisor, Guest Launcher, maintenance builder/VM, two-boot
provisioner, and loopback-to-vsock proxy. This document records what automated
tests establish and what still requires a supported ARM macOS machine. It does
not claim that an Apple Virtualization integration run occurred in this
workspace.

## Automated host-independent evidence

The Rust tests exercise:

- stable Project IDs, exclusive locks, strict registry/compatibility parsing,
  and non-destructive refusal of old `.viber/instance.raw` disks;
- explicit-only Active Configuration diffs and bounded, deterministic launch
  plan serialization;
- no-follow bounded reads, private atomic files, strict guest status/public-key
  parsing, and exact host-key pin refusal;
- generated OpenSSH configuration with loopback targeting, dedicated identity,
  strict pins, and disabled agent/X11 forwarding;
- deterministic uncompressed `newc`, bounded Debian `ar` parsing, pinned input
  size/digest checks, and atomic artifact publication;
- bidirectional proxy traffic, half-close, abrupt disconnect, cancellation, and
  shared connection limits using Unix and loopback TCP sockets;
- CLI rejection of removed serial options while retaining provisioning script
  arguments.

The macOS adapters configure a normal Project VM with exactly one virtio socket,
network and VirtioFS devices, and no serial devices. The Maintenance VM has a
Linux boot loader, target disk, two VirtioFS devices, no network/vsock, and no
serial device. Those source-level facts are not a substitute for running Apple
Virtualization.

## Consolidated ARM macOS checklist

Run these checks on a disposable copy of a Project and disk. Record commands,
macOS version, hardware, Viber commit, guest status/logs, and pass/fail results.

### Build and maintenance artifacts

- Run `./scripts/test.sh`, `cargo build --release --locked`, and validate the
  release binary's virtualization entitlement.
- From an empty maintenance cache, build twice; repeat twice from a warm cache.
- Corrupt each downloaded package separately and confirm digest validation fails
  before a VM starts and does not silently alter the cached file.
- Confirm the pinned kernel boots the generated initramfs, loads virtio block,
  ext4, and VirtioFS support, validates `/dev/vda1` as ext4, injects the launcher,
  writes launch-ID-matched success, unmounts, and powers off.
- Inject a controlled maintenance failure and confirm bounded failure status plus
  a still-bootable copied target disk.
- Inspect both VZ configurations (or instrument configuration arrays) and confirm
  exactly zero serial ports.

### Two-boot provisioning

- Start with a fresh copy of the pinned Debian nocloud image and an empty
  template path.
- Complete maintenance injection followed by normal EFI provisioning for every
  bundled profile and at least one custom script.
- Confirm `openssh-server` and `socat` are installed, the Guest Launcher unit is
  enabled, no logout shutdown/history-console hacks remain, and template
  `/etc/ssh/ssh_host_*` keys are absent after shutdown.
- Make a custom script fail with a known exit code. Confirm the phase/exit status
  is preserved, the guest shuts down, bounded logs remain inspectable, and no
  template is published.
- Confirm incompatible cached templates and old `.viber/instance.raw` are reported
  without any byte or metadata change.

### Supervisor and native SSH

- Run bare `viber`; inspect `viber plan`, `status`, and `logs`; use the printed
  `ssh -F ... viber-...` target.
- Verify key-only root login and exact stable host-key pinning. Confirm guest
  `sshd` listens only on `127.0.0.1:22`, the host listener is only
  `127.0.0.1:<dynamic>`, and no guest-NIC port 22 is reachable.
- Disconnect and reconnect while guest background work continues. A bare `viber`
  must reuse the one VM and print the same working target.
- Open concurrent shells and run SCP, SFTP, noninteractive commands, `ssh -L`,
  and `ssh -R`. Confirm half-closes and repeated connect/disconnect loops clean
  up without exhausting the 64-connection pool.
- Repeat all transport checks under both `nat` and `vznat`; change host networks
  and exercise sleep/wake because SSH transport should remain vsock-based.
- Supply an omitted option and confirm no mismatch. Supply a conflicting explicit
  CPU/RAM/network/mount option and confirm a field-level refusal without restart.
  Use explicit `viber restart` and confirm the new Active Configuration.
- Run `viber stop`; confirm graceful request, bounded force-stop fallback, proxy
  cancellation, lock release, socket cleanup, and persisted stopped state.
- Send SIGTERM to the detached supervisor and confirm the same bounded shutdown.
- Kill the supervisor, then start again; confirm stale socket/state recovery and
  that the disk lock prevents two owners. Exercise a stale-looking PID value.
- Force runtime mount, identity, sshd-validation, and socat failures separately.
  Each must persist bounded status/logs, stop the VM, and direct the user to
  `viber logs`/`viber repair` as appropriate.

### Trust boundary inspection

- Confirm state, disk, metadata, EFI variables, socket, lock, logs, client keys,
  known-hosts, and SSH config are under the private host state directory and not
  under the Project.
- Confirm directories are `0700`, trusted files/private key are `0600`, parsed
  inputs reject symlinks/oversize/truncation, and SSH config never enables the
  user's agent or X11 forwarding.
- Copy a Project while the original still exists and confirm conflict refusal;
  run `viber rekey` on the intentional copy and confirm a distinct identity/key.
- Rename a Project after removing the old path and confirm the host registry
  updates safely.

Only after this checklist passes should the Apple-specific spikes be described
as proven rather than source-complete.
