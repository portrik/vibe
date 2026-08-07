# Viber

Viber runs one background Linux **Project VM** for a host Project on an ARM Mac.
The VM is reached with the system OpenSSH client over a loopback-only
TCP-to-virtio-vsock proxy. Viber itself does not emulate a terminal and configures
no virtual serial ports.

Requirements are an ARM Mac running macOS 13 or newer and a network connection
for the first Debian/template build.

## Install

Download `viber-macos-arm64.zip` from the
[latest release](https://github.com/lynaghk/viber/releases/tag/latest), put `viber`
on `PATH`, and run it from a Project directory. To build from a checkout:

```sh
mise install --locked
cargo build --release --locked
```

The binary needs Apple's `com.apple.security.virtualization` entitlement. Viber
ad-hoc signs and re-executes itself when necessary.

## Project VM lifecycle

```text
viber                 start or reuse the Project VM; print its SSH Target
viber plan            print the resolved plan without starting or changing a VM
viber status          print persisted supervisor/readiness state
viber logs            print bounded supervisor and guest-setup logs
viber stop            request guest shutdown, then use a bounded force-stop
viber restart [...]   stop and start with an explicit replacement configuration
viber repair          reinstall the Guest Launcher into a stopped compatible disk
viber rekey           assign an intentionally copied Project a new identity
```

A successful start prints a command such as:

```text
Project VM ready
ssh -F /Users/me/.local/state/viber/projects/7d.../ssh/ssh_config viber-7d...
```

Run that command for an interactive shell, or use the same `-F` and alias with
normal OpenSSH commands, SCP/SFTP, editor integrations, and forwarding. Closing
an SSH connection does **not** stop the VM or background guest work. A later bare
`viber` reuses the same VM.

A running VM's Active Configuration is immutable. Omitted start flags express no
preference. Explicit flags that differ are rejected with a field-level diff;
use `viber restart` to change supported runtime settings.

```text
--image NAME
--cpus COUNT
--ram MEGABYTES
--network nat|vznat
--no-default-mounts
--mount HOST:GUEST[:read-only|read-write]
```

The old run-mode `--send`, `--expect`, `--script`, and `--env` options no longer
exist. Use native SSH for commands and environment handling.

## Provisioning

```text
viber provision [--base NAME|PATH] [--image NAME] [--replace]
               [--cpus COUNT] [--ram MEGABYTES]
               [@built-in|path/to/script.sh]...
```

Provision script arguments remain supported and run in order. Viber creates a
compatible template with two serial-free boots:

1. a Maintenance VM built from pinned Debian kernel and BusyBox packages injects
   the stable Guest Launcher into a temporary disk copy;
2. a normal EFI boot runs the bundled base script and requested scripts through
   a read-only host control share, validates status, removes template SSH host
   keys, and powers off.

The template is published only after both boots succeed. The default template is
built automatically on first start and includes all built-in profiles.

## Identity, disks, and SSH trust

The Project contains only `.viber/project-id`, a non-secret claim. Authoritative
state is host-only:

```text
${XDG_STATE_HOME:-$HOME/.local/state}/viber/projects/<project-id>/
```

Viber intentionally ignores the production `.vibe` Project marker and Vibe's
host state/cache trees. Both tools can therefore operate from the same Project
without sharing identities, disks, locks, sockets, keys, templates, or guest
service names.

That private directory holds the Project disk, compatibility metadata, lock,
control socket, Active Configuration, logs/status, EFI variables, a dedicated
SSH client key, exact server host-key pins, and generated OpenSSH config. None of
these trusted files is placed in the shared Project tree.

Templates and maintenance downloads live below
`${XDG_CACHE_HOME:-$HOME/.cache}/viber`. Existing pinned maintenance downloads
are verified before any VM boots. If one has the wrong type, size, or digest,
Viber fails closed and leaves it untouched; move or remove the named download
explicitly before retrying. A Project-specific loopback port is selected
dynamically. Guest `sshd` itself listens only on guest loopback; a
systemd-managed `socat` process exposes it on a fixed virtio-vsock port. Password,
keyboard-interactive, agent, and X11 authentication/forwarding are disabled by
the Viber policy; public-key login and standard TCP forwarding are supported.

This cutover is intentionally incompatible with old serial-era disks. Viber will
not start or modify `.viber/instance.raw`, and it will not silently replace cached
templates lacking compatible metadata. Preserve/move those files explicitly,
then reprovision. `viber repair` is for compatible disks, not migration.

## Sharing and networking

By default Viber shares the Project at `/root/<project-name>`, a guest mise cache,
and a small set of existing user tool credential/configuration directories when
they exist (`.m2`, Cargo's registry, `.codex`, `.claude`, `.gemini`, and `.pi`).
These writable convenience shares are opt-out: use `--no-default-mounts` and add
only the explicit `--mount` entries you want. They are not Viber SSH trust or
state paths; the dedicated SSH client identity, host-key pins, Active
Configuration, and control state remain host-only.

The guest masks the Project's `.git`, production `.vibe`, and experimental
`.viber` paths as a convenience, not as a security boundary. Guest root can
bypass those cosmetic bind/tmpfs masks by accessing or remounting the writable
Project share through its VirtioFS staging mount. More generally, guest root can remount writable VirtioFS shares, so expose
only data and credentials you intend the sandbox to access.

`nat` uses Viber's bundled user-mode network helper. `vznat` uses Apple's
`VZNATNetworkDeviceAttachment`. SSH transport uses virtio-vsock and therefore
does not depend on either guest network mode. Viber never binds an SSH target to a
LAN address.

## Validation status

Host-independent unit tests cover Project identity/locking and old-disk refusal,
explicit constraint diffing and plan parsing, bounded no-follow file reads,
status/key validation, SSH pin/config generation, deterministic initramfs and
Debian archive parsing, the stream proxy, and CLI removal of serial options.

Apple Virtualization behavior cannot be established on a non-macOS host. Before
a release, run `./scripts/test.sh` and complete the macOS checklist in
[`docs/spikes-native-ssh.md`](docs/spikes-native-ssh.md), including cold/warm
maintenance builds, full provisioning, concurrent SSH/SFTP/forwarding, NAT and
VZNAT, crash recovery, setup-failure shutdown, and verification that both VM
configurations contain zero serial devices.

## Development

```sh
./scripts/format.sh
./scripts/test.sh
```

See [`docs/ssh-exploration-plan.md`](docs/ssh-exploration-plan.md) and the ADRs
for the fixed architecture and security constraints.
