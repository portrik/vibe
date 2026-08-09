# Native SSH and background Project VM exploration

This document turns [ADR-0001](adr/0001-background-project-vms-over-native-ssh.md) and [ADR-0002](adr/0002-serial-free-local-provisioning.md) into a risk-first feasibility and implementation plan. It does not implement the feature.

## Goals

- Keep one Project VM running independently of any SSH Connection.
- Use standard OpenSSH clients for shells, commands, file transfer, editor integrations, and TCP forwarding.
- Remove serial devices, terminal multiplexing, hidden-history setup, and serial output parsing.
- Keep the downloaded Debian nocloud image and run provisioning locally.
- Make requested configuration, active configuration, setup work, state, and failures inspectable.
- Preserve Viber's default NAT and VZNAT choices; SSH transport must not depend on either.

## Non-goals

- Remote/LAN SSH exposure.
- Password authentication or host SSH-agent forwarding.
- Live reconfiguration of a running VM.
- Automatic migration of pre-SSH instance or template disks.
- A global daemon, launchd service, container, or cloud provisioning service.
- Replacing OpenSSH with an embedded SSH client or server.

## User model

A bare `viber` invocation becomes “ensure this Project VM is running, wait until it is ready, and publish its SSH Target.” It does not become an SSH client.

Example shape:

```text
$ viber --ram 4096
Project VM ready
ssh -F /host-only/viber/projects/7d.../ssh_config viber-7d...

$ ssh -F /host-only/viber/projects/7d.../ssh_config viber-7d...
root@viber:~/my-project#
```

The planned lifecycle operations are:

```text
viber                 start or reuse; print the SSH Target
viber plan            print the resolved launch plan without side effects
viber status          print supervisor and guest readiness state
viber logs            print persisted supervisor and guest-setup logs
viber restart [...]   explicitly replace the running Active Configuration
viber stop             graceful shutdown, then bounded force-stop
viber repair           reinstall the Guest Launcher using the Maintenance VM
viber rekey            assign a copied Project a new Project ID and SSH identity
viber provision ...   create a compatible template without serial
```

Exact command spelling remains an implementation-level CLI review item. The behavioral contract is fixed.

Run-mode `--send`, `--expect`, `--script`, and `--env` are removed. Native SSH handles commands and scripts; users manage connection environment through their own SSH/shell configuration. Provisioning scripts remain supported by `viber provision`.

## Runtime architecture

```text
                         host-only Viber store
                    +----------------------------+
                    | Project registry           |
CLI command <------>| supervisor Unix socket     |
                    | Active Configuration       |
                    | client key + known_hosts   |
                    | ssh_config + logs/status   |
                    +-------------+--------------+
                                  |
                                  v
                     per-Project supervisor
                    +----------------------------+
OpenSSH ----------->| 127.0.0.1:<dynamic port>   |
                    | TCP <-> virtio-vsock proxy |
                    | VZVirtualMachine owner     |
                    | graceful lifecycle         |
                    +-------------+--------------+
                                  |
                         Apple virtio-vsock
                                  |
                                  v
                    +----------------------------+
                    | socat VSOCK-LISTEN:<port>  |
                    |       -> 127.0.0.1:22       |
                    | loopback-only sshd         |
                    | Guest Launcher             |
                    +----------------------------+
                              Project VM
```

### Per-project supervisor

One detached Viber process owns one `VZVirtualMachine`, its network helper, dynamic loopback listener, virtio-vsock connections, and disk lock. A host-only Unix socket accepts narrow lifecycle/status requests from later Viber invocations.

The supervisor must:

- hold an exclusive lock for the disk and Project ID;
- atomically persist state transitions and the SSH Target;
- service the Foundation main run loop required by Apple Virtualization;
- marshal host-to-guest `connect(toPort:)` calls onto the VM queue;
- proxy every accepted loopback TCP connection to a separate virtio-socket connection;
- preserve half-close behavior and bound connection/thread resources;
- handle SIGTERM and `viber stop` with guest poweroff followed by force-stop timeout;
- treat stale sockets, PID reuse, truncated state, and a crashed prior supervisor as normal recovery cases.

A single user daemon and launchd registration are deliberately excluded.

### Active Configuration

Build one typed `ResolvedLaunchPlan` before starting a VM. It is the source for:

- `viber plan` output;
- VM construction;
- the read-only guest control input;
- the persisted Active Configuration;
- mismatch diffs for an already-running VM.

When a Project VM is running, omitted startup flags mean “no preference.” Only explicitly supplied flags constrain the Active Configuration. Any mismatch is rejected with a field-level diff and instructions to use explicit restart.

Likely plan fields include Project ID/root, disk identity, image provenance, CPU/RAM, network mode, host shares and guest targets, read-only modes, guest-contract version, maintenance-input version, and SSH policy. Secret key material is never rendered.

### Project identity and host state

A random stable Project ID is created with a new managed instance. The project-local marker is a non-authoritative claim because the guest can reach the underlying Project VirtioFS share. The host-only registry remains authoritative and validates every claim.

Expected behavior:

- rename/move with the old path absent: update the registry path;
- same ID at two existing paths: refuse and offer `viber rekey`;
- malformed, unknown, or conflicting IDs: fail closed;
- copied pre-SSH state without compatible metadata: require manual recreation.

No guest-writable path may be used as a host executable, OpenSSH config, private key, known-hosts file, control socket, or authoritative state record.

## SSH contract

### Client identity

Generate one dedicated client keypair per Project ID in the host-only Viber store. The private key is mode `0600` and is never shared with the guest. The guest receives only the public key and replaces Viber-managed root authorization on each boot.

The generated SSH Target should set at least:

```text
Host viber-<stable-id>
  HostName 127.0.0.1
  Port <dynamic-port>
  User root
  IdentityFile <host-only-path>
  IdentitiesOnly yes
  UserKnownHostsFile <host-only-path>
  HostKeyAlias viber-<stable-id>
  StrictHostKeyChecking yes
  ForwardAgent no
```

### Server identity

Templates must not retain shared OpenSSH host keys. A Project VM generates host keys on first boot, publishes the public keys through the status share, and retains private host keys only in its disk. Viber writes a Project-specific known-hosts file keyed by the stable `HostKeyAlias`.

Status data is untrusted input: validate key type, line length, field count, and launch ID before writing OpenSSH files. Write config and known-hosts files atomically.

### Guest SSH policy

The host-supplied run entrypoint configures:

- loopback-only `sshd`;
- root login by public key only;
- disabled password and keyboard-interactive authentication;
- standard shell, command, SCP/SFTP, and TCP-forwarding channels;
- disabled X11 and host agent forwarding in the generated client target;
- `GatewayPorts no` so remote forwards do not become guest-LAN listeners by default.

A systemd-managed Debian `socat` service relays:

```text
VSOCK-LISTEN:<fixed-guest-port>,reuseaddr,fork
    -> TCP:127.0.0.1:22
```

Interactive SSH shells change to the mounted Project through a narrowly scoped SSH/profile hook. Noninteractive commands and SSH subsystems retain normal OpenSSH working-directory semantics.

## Guest control and readiness

Configure three distinct VirtioFS concerns:

1. Existing user directory shares.
2. A reserved read-only control share containing the current entrypoint and launch input.
3. A reserved writable status share containing bounded logs and structured state for one unique launch ID.

The persisted Guest Launcher is intentionally small and stable. It mounts the reserved shares, validates their basic shape/version, and executes the host-supplied entrypoint. It does not contain the evolving mount, SSH, or provisioning policy.

A run entrypoint performs deterministic setup, writes phase/status records, configures SSH, starts sshd and socat, and reports ready. The supervisor then opens a loopback connection and verifies an SSH protocol banner before publishing the SSH Target.

Setup failure behavior:

1. Persist validated failure state and bounded setup logs into the host-only store.
2. Request graceful guest shutdown.
3. Force-stop after the normal timeout if necessary.
4. Return an error pointing to `viber logs` and, where relevant, offline `viber repair`.

There is no serial fallback.

## Serial-free provisioning

### First-use maintenance builder

On first use, construct and cache a purpose-built ARM64 maintenance kernel/initramfs from pinned official Debian inputs rather than downloading a Viber-prepared disk.

The builder should:

- download exact kernel/modules and BusyBox package inputs over HTTPS;
- verify hardcoded cryptographic digests before extraction;
- extract only declared files with path-traversal and size checks;
- generate a deterministic `newc` initramfs in Rust or through a tightly controlled host tool boundary;
- include only required virtio block, ext4, and VirtioFS support plus the Viber `/init`;
- key the cache by input hashes and builder format version;
- build to a temporary path and atomically rename on success.

Do not resolve mutable `latest` package URLs without a pinned checksum manifest.

### Maintenance VM

Use `VZLinuxBootLoader` with the constructed kernel/initramfs. Attach the target raw disk as the first block device and attach read-only control plus writable status shares. No serial device is configured.

The maintenance `/init` should have one narrow job:

1. Mount kernel pseudo-filesystems required by its tools.
2. Load required modules.
3. Locate and mount the expected target root partition with explicit filesystem checks.
4. Mount the control and status VirtioFS tags.
5. install or repair the versioned Guest Launcher and systemd enablement.
6. `sync`, write success/failure status for the launch ID, unmount, and power off.

It must never run arbitrary target provisioning scripts or mutate unrelated target configuration.

### Provisioning flow

A compatible image is produced with two boots:

1. Maintenance boot injects the Guest Launcher into a temporary copy of the nocloud disk.
2. Normal EFI boot supplies a provisioning entrypoint through the read-only share. The Guest Launcher runs the existing ordered scripts in the live target OS, reports status, and powers off on success.

Only after both boots succeed is the temporary raw disk atomically renamed to the requested template path. Failure preserves logs but not a partially published template.

The base provisioning script must additionally install and configure OpenSSH and Debian socat, install the stable profile/launcher support needed at runtime, and remove template SSH host keys before final poweroff.

## Compatibility boundary

The SSH redesign is intentionally breaking:

- old `.viber/instance.raw` disks are not started;
- old cached templates are not silently replaced;
- users manually move/delete incompatible instances and explicitly recreate templates;
- arbitrary external disks require compatible host metadata or an explicit repair/reprovision workflow;
- `viber repair` restores the Guest Launcher on an otherwise compatible disk; it is not a supported migration path for pre-SSH images;
- no automatic old-disk migration path is promised.

Detection must happen before attempting a normal boot. Error messages should identify the incompatible path and give non-destructive backup/recreation commands.

## Security invariants

- Listen only on host loopback; no LAN bind option in the first version.
- Never place trusted host configuration in the shared Project tree.
- Treat Project markers, status files, guest logs, SSH public keys, and disk metadata as untrusted input.
- Keep host store directories private to the user and private keys mode `0600`.
- Pin both client authorization and server host identity per Project ID.
- Never use a built-in shared SSH private key or password.
- Do not forward the user's SSH agent.
- Do not log private key material, environment secrets, or unrestricted guest output.
- Bound all parsed fields, status/log sizes, connection counts, timeouts, and maintenance extraction sizes.
- Hold an exclusive disk lock for the entire Project VM lifetime.
- Preserve the existing warning that root in the guest can remount exposed VirtioFS shares; moving SSH/control trust outside those shares is mandatory, but redesigning Project sharing is outside this feature.

## Risk-first exploration

Do not begin with the CLI or daemon refactor. Prove the two uncertain platform seams first in isolated prototypes.

### Spike 1: maintenance injection

Build a throwaway prototype that:

- constructs an ARM64 initramfs from pinned Debian inputs on macOS;
- boots it with `VZLinuxBootLoader` and no serial device;
- mounts a copied nocloud disk and the two reserved VirtioFS shares;
- injects a marker plus minimal systemd unit;
- reports success through the status share and powers off;
- proves the marker exists on the following normal boot through the host-visible status channel.

Exit criteria: repeatable twice from a cold cache and twice from a warm cache; corrupted downloads fail before boot; target disk remains bootable after an injected failure.

### Spike 2: virtio-vsock SSH proxy

Using a manually prepared compatible disk, prove that the supervisor can:

- configure exactly one `VZVirtioSocketDeviceConfiguration`;
- connect from host to a fixed guest vsock port;
- proxy a dynamically bound loopback TCP listener to a fresh `VZVirtioSocketConnection` per client;
- complete key-only OpenSSH login;
- run concurrent shells, SFTP/SCP, `ssh -L`, and `ssh -R`;
- survive client half-closes and terminate all proxy work on VM stop;
- work under both `nat` and `vznat` guest networking.

Exit criteria: no serial device, no guest-NIC port 22 listener, and clean teardown under repeated connect/disconnect loops.

### Spike 3: Guest Launcher and live provisioning

Prove the two-boot flow from an untouched copy of the pinned nocloud image:

- maintenance injection;
- normal boot into the Guest Launcher;
- execution of current built-in provisioning scripts as a live OS;
- creation of a reusable template with host keys removed;
- creation and SSH startup of a Project instance from that template.

Exit criteria: all existing built-in provision profiles work; a failing custom script returns its exact phase/exit status and does not publish the template.

## Staged implementation after feasibility

1. **Extract typed launch planning** from `src/main.rs`; add deterministic rendering and explicit-vs-omitted flag tracking.
2. **Add host-only Project registry/store** with Project ID conflict handling, atomic files, locks, and permissions.
3. **Implement maintenance artifact construction** and the injection-only Maintenance VM.
4. **Implement the Guest Launcher contract** and adapt provisioning to the two-boot status-driven flow.
5. **Implement the per-project supervisor** and its host-only control protocol.
6. **Implement SSH identity/pinning and the virtio-vsock proxy**.
7. **Cut over the CLI** to background start/reuse plus native SSH target publication.
8. **Delete serial machinery**: login actions, output monitor, terminal raw mode, resize serial port, stdin/stdout muxing, and console-specific bash-history setup.
9. **Add compatibility errors and documentation**, then remove obsolete run-mode options.

Suggested module seams after the spikes—not before—are `project`, `launch_plan`, `supervisor`, `ssh`, `guest_contract`, `maintenance`, `provision`, `vm`, and the existing `networking`. The supervisor should depend on narrow VM and SSH-transport interfaces so state-machine tests do not require Apple Virtualization.

## Verification strategy

### Host-only automated tests

- Project ID create/move/copy/rekey scenarios.
- Explicit constraint versus Active Configuration diffing.
- Atomic state/config writes and strict permissions.
- SSH config and known-hosts rendering with hostile input.
- Control/status parser bounds, stale launch IDs, and truncated files.
- Supervisor state transitions, crash recovery, stop escalation, and disk locking.
- Bidirectional proxy half-close and cancellation using local socket pairs.
- Deterministic `newc` generation and hostile archive/package extraction fixtures.
- Compatibility detection that never overwrites old disks.

### macOS integration tests

- Maintenance cold/warm construction and injection.
- Full default provisioning from the pinned nocloud image.
- Start, discover, connect, disconnect, reconnect, restart, and stop.
- Multiple concurrent SSH Connections.
- NAT and VZNAT operation.
- SCP/SFTP and TCP forwarding.
- Host sleep/wake and network changes while SSH transport remains vsock-based.
- Supervisor crash followed by stale-state recovery.
- Setup failure persistence followed by automatic shutdown.

### Manual acceptance

- A user can inspect the exact resolved plan before launch.
- No setup command appears in bash history because no setup uses an interactive shell.
- No serial port is configured in either maintenance or Project VMs.
- A normal SSH disconnect leaves background work running.
- A later bare `viber` prints a working SSH Target without changing Active Configuration.
- A conflicting explicit flag prints a useful diff and does not restart the VM.
- Old disks receive a clear, non-destructive incompatibility error.

## Primary references

- Apple `VZVirtioSocketDeviceConfiguration` and host `connect(toPort:)`: <https://developer.apple.com/documentation/virtualization/vzvirtiosocketdeviceconfiguration>
- Apple `VZLinuxBootLoader`: <https://developer.apple.com/documentation/virtualization/vzlinuxbootloader>
- Linux initramfs buffer format: <https://www.kernel.org/doc/html/latest/driver-api/early-userspace/buffer-format.html>
- Debian socat VSOCK support: <https://manpages.debian.org/trixie/socat/socat.1.en.html>
- Current implementation entry points: `src/main.rs`, `src/networking.rs`, `provisioning/base.sh`, and `helpers/viber-usernet/main.go`
