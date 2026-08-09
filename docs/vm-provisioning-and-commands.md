# VM provisioning and command lifecycle

This document describes how Viber provisions, starts, manages, and connects to a Project VM on Apple Silicon macOS. It reflects the current serial-free, two-boot provisioning design and the commands exposed by the `viber` executable.

## Core concepts

- **Template** — a reusable raw disk image stored in Viber's cache. The default template is provisioned from the pinned official Debian nocloud ARM64 image.
- **Project** — the canonical current working directory plus its Viber identity in `.viber/project-id`.
- **Project disk** — a private copy of a template owned by one Project ID.
- **Maintenance VM** — a transient VM booted from Viber's purpose-built kernel and initramfs. It mounts a target disk offline and installs or refreshes the stable Guest Launcher.
- **Project VM** — the normal Debian VM booted from the Project disk.
- **Guest Launcher** — the small systemd-launched program installed in the disk. On every boot it mounts Viber's control and status shares, stages the current host-supplied entrypoint, and executes it.
- **Supervisor** — a detached, per-Project host process that owns the running Project VM, its lifecycle lock, control socket, loopback SSH listener, and VSOCK proxies.
- **Active Configuration** — the resolved image, CPU, RAM, network, and share configuration persisted for a Project. It is immutable while the VM is running.

## Host state and cache locations

Unless the corresponding XDG environment variable is set, Viber uses:

- Cache and templates: `~/.cache/viber/`
- Project registry and runtime state: `~/.local/state/viber/projects/<project-id>/`
- Project marker: `<project-root>/.viber/project-id`
- Provisioning failure diagnostics: `~/.cache/viber/provision-failures/`

A Project's host-only state includes:

- `instance.raw` and `disk.meta` — Project disk and ownership/compatibility metadata
- `active-plan` and `pending/` — active and pending launch plans
- `control/` and `guest-status/` — VirtioFS control/status content
- `ssh/` — client key, pinned guest host keys, and generated SSH config
- `supervisor.sock`, `supervisor.lock`, and `launch.lock` — lifecycle coordination
- `state` and `logs/` — bounded status and diagnostics
- `efi-variables` — persistent EFI variable store

The Project marker is intentionally the only Project identity stored in the working tree. VM disks, keys, control files, and logs remain in host-only state.

## First `viber` run: complete provisioning and startup

A bare `viber` is equivalent to `viber start`. On the first run in a Project, the following happens.

### 1. Prepare the host process

1. Viber verifies that its executable has the Virtualization.framework entitlement.
2. If necessary, it ad-hoc signs itself and re-executes the same command.
3. It discovers or creates the host state and cache directories with private permissions.

### 2. Establish Project identity

1. Viber canonicalizes the current directory.
2. It rejects legacy or incompatible Project-disk layouts.
3. If `.viber/project-id` does not exist, Viber generates a random 128-bit Project ID and publishes it atomically.
4. It creates an authoritative host registry record mapping that ID to the canonical Project path.
5. It creates the Project's private host-state directories.
6. A launch-coordination lock ensures concurrent `viber` callers cannot both launch the Project.

If a copied Project has an ID already claimed by another existing path, Viber refuses to start it and directs the user to `viber rekey`.

### 3. Resolve the launch plan

1. Explicit start options are validated.
2. Missing values inherit the previous Active Configuration when one exists; otherwise defaults are used:
   - image: `default`
   - CPUs: `2`
   - RAM: `2048` MB
   - network: `nat`
   - default mounts: enabled
3. Viber adds the default shares on the first launch:
   - the Project directory at `/root/<project-directory-name>`, read-write;
   - the shared guest mise cache when available;
   - selected existing host tool/cache directories such as Maven, Cargo, Codex, Claude, Gemini, and Pi state.
4. Explicit `--mount` shares are appended unless default mounts are disabled.
5. The resolved plan is written as a private pending plan.

Inside the guest, `.git`, `.vibe`, and `.viber` within the default Project mount are hidden. This keeps host repository and Viber identity metadata out of the guest view.

### 4. Ensure the default template exists

If `~/.cache/viber/default.raw` does not exist, Viber provisions it under an exclusive template lock.

1. Download the pinned official Debian nocloud ARM64 archive when it is not cached.
2. Verify its expected size and SHA-512 digest.
3. Extract the raw Debian disk safely and expand the temporary disk to a sparse 100 GiB image.
4. Ensure cached Maintenance artifacts exist:
   - download the pinned Debian kernel/modules and BusyBox inputs;
   - verify their expected sizes and cryptographic digests;
   - accept Debian's `usr/lib/modules/<release>` package layout;
   - map modules to the canonical initramfs path `lib/modules/<release>`;
   - synthesize the module dependency metadata needed by the Maintenance environment;
   - build and cache the Maintenance kernel/initramfs artifacts.

### 5. Maintenance boot: install the Guest Launcher

1. Viber prepares separate VirtioFS directories:
   - a read-only control share;
   - a writable status share.
2. It creates a unique launch ID for the Maintenance boot.
3. A transient Maintenance VM boots the purpose-built initramfs with the temporary disk attached.
4. The Maintenance guest loads the required VirtIO block and ext4 modules.
5. It discovers the Debian target partition by mounting candidates and validating `/etc/os-release`.
6. It installs the Guest Launcher and its systemd unit into the target disk.
7. It syncs and unmounts the disk, publishes a launch-ID-bound terminal status, and powers off.
8. The host requires a validated success status and a normal VM stop before continuing.

This phase does not use a serial console and does not log into the target operating system.

### 6. Normal boot: provision the live Debian system

1. Viber creates a new provisioning launch ID.
2. It prepares a read-only control share containing:
   - provisioning metadata;
   - the provisioning entrypoint;
   - an ordered set of scripts.
3. The stable Guest Launcher boots under systemd, mounts the read-only control share and writable status share, validates the launch ID and contract version, and copies executables to `/var/lib/viber/staged`.
4. The provisioning entrypoint always runs the built-in `base` script first.
5. For the automatically created `default` template, it then runs every other built-in script: Claude, Codex, Gemini, Pi, and Rust.
6. Script output is captured in a bounded provisioning log. Progress and terminal status use separate files.
7. After all scripts pass, the guest removes transient staging data and SSH host identity, syncs the disk, publishes `state=success`, waits for status visibility, and powers off.
8. The host validates the status contract and launch ID. It tolerates transient VirtioFS snapshots and can validate an immutable bounded host-side status copy after VM teardown.
9. Success is accepted only after the provisioning VM is no longer running.
10. Viber atomically publishes the completed template and compatibility metadata. A failed run never replaces an existing template.

On failure, bounded status and setup logs are preserved beneath `~/.cache/viber/provision-failures/`.

### 7. Create the Project disk

1. Viber validates the template and its compatibility metadata.
2. It atomically copies the template to the Project's host-state `instance.raw`.
3. It writes disk metadata binding that disk to the Project ID.
4. A Project disk is never implicitly replaced by selecting another `--image`.

### 8. Spawn the Project supervisor

1. Viber starts a detached `__supervise` child in a new session.
2. The supervisor acquires the authoritative Project VM lock.
3. It validates the pending plan and Project disk ownership.
4. It creates a private Unix control socket and binds an ephemeral TCP port on loopback only.
5. It creates or loads a host-side Ed25519 SSH client identity.
6. It prepares the runtime control share with the launch plan, launch ID, authorized client key, and runtime entrypoint.
7. It persists the plan as the Active Configuration and reports `state=starting`.

### 9. Runtime guest setup

1. The Project VM boots from `instance.raw`.
2. The Guest Launcher mounts the read-only control share and writable status share and stages the runtime entrypoint.
3. The runtime entrypoint mounts configured VirtioFS shares at their guest paths and applies read-only remounts where requested.
4. It installs the host-generated authorized key for root.
5. When the Project ID changed, it regenerates guest SSH host keys and records the Project ID in the guest.
6. It writes the restricted SSH daemon configuration and starts SSH.
7. It starts a guest `socat` bridge from virtio-vsock port `2200` to guest loopback SSH port `22`.
8. It validates local SSH readiness.
9. It advertises only contract-supported host keys: Ed25519, ECDSA P-256, and RSA.
10. It removes staged control data and publishes `state=ready` with the current launch ID and host keys.

### 10. Publish native SSH access

1. The supervisor validates the guest status and launch ID.
2. It pins the advertised guest host keys in the Project's host-only `known_hosts` file. A later host-key change fails closed.
3. It writes a strict per-Project OpenSSH config: root user, key-only authentication, pinned host keys, no agent forwarding, and no X11 forwarding.
4. It connects the host loopback listener to guest VSOCK port `2200`.
5. Each accepted TCP and VSOCK stream is put into blocking mode before bounded proxy workers copy data in both directions.
6. The `VZVirtioSocketConnection` object remains retained for the corresponding proxy lifetime.
7. The supervisor verifies that the SSH server identification is reachable through the complete loopback-to-VSOCK path.
8. It publishes `state=ready` and the loopback port.
9. The foreground `viber` command prints the host-only SSH command and exits. The detached supervisor and Project VM keep running.

Disconnecting SSH does not stop the VM.

## Commands

### `viber` / `viber start`

Starts a new Project VM or reuses the existing one.

```text
viber [start] [--image NAME] [--cpus N] [--ram MB] [--network nat|vznat]
              [--no-default-mounts]
              [--mount HOST:GUEST[:read-only|read-write]]...
```

Step by step:

1. Sign/re-exec the binary when required.
2. Resolve or create the current Project identity.
3. Acquire the launch-coordination lock.
4. If a responsive supervisor owns the Project:
   - wait if it is still starting;
   - compare only explicitly requested options with the Active Configuration;
   - reject differences and direct the user to `viber restart`;
   - revalidate readiness and print the existing SSH target.
5. If no supervisor owns the Project:
   - reject stale/foreign socket state;
   - inherit the prior plan where applicable;
   - resolve defaults and requested changes;
   - create/provision the selected template if needed;
   - create the Project disk if needed;
   - spawn the supervisor and wait for `ready`;
   - print the SSH target.

Options:

- `--image NAME` — select the template when creating a Project disk. It cannot replace an existing Project disk.
- `--cpus N` — 1 through 64 virtual CPUs.
- `--ram MB` — 256 through 1,048,576 MB.
- `--network nat` — default bundled user-mode NAT helper.
- `--network vznat` — Virtualization.framework's native NAT attachment.
- `--no-default-mounts` — omit all automatically added shares.
- `--mount HOST:GUEST[:MODE]` — add a canonical host directory at a safe absolute guest path. Mode defaults to `read-write`; `read-only` is also supported.

### `viber plan`

Prints the launch plan without starting, stopping, provisioning, or creating Project identity.

```text
viber plan [START OPTIONS]
```

Step by step:

1. Resolve the current directory read-only.
2. If no Project exists, render a pending plan with placeholders for the future Project ID and disk.
3. If a Project exists, read and relocate the inherited Active Configuration when the Project directory moved.
4. Apply explicit options and mount rules.
5. Print the serialized resolved plan.

Use this command to inspect defaults and proposed changes before `start` or `restart`.

### `viber status`

Prints the current Project supervisor state.

```text
viber status
```

Step by step:

1. Resolve the current Project without creating one.
2. Query the supervisor's private Unix control socket.
3. If the socket is unavailable, read the persisted state file.
4. A persisted `ready` state without a live supervisor is rendered as `unavailable`, preventing stale readiness from being trusted.

Typical states include `starting`, `ready`, `stopping`, `stopped`, `failed`, and `unavailable`. State records also include the launch ID, PID, port when applicable, and a bounded message.

### `viber logs`

Prints bounded persisted logs for the current Project.

```text
viber logs
```

Step by step:

1. Resolve the current Project without creating one.
2. Read each available host-side log with a size bound.
3. Escape untrusted/non-printable guest output before displaying it.
4. Print sections for available artifacts:
   - `supervisor.log`
   - `viber-usernet.log`
   - `guest-status`
   - `guest-setup.log`
   - `guest-vsock.log`

`supervisor.log` is append-only within its bound, so it can contain historical failures followed by a later successful launch.

### `viber stop`

Gracefully stops the current Project VM and its supervisor.

```text
viber stop
```

Step by step:

1. Resolve the current Project without creating one.
2. Send `stop` over the private supervisor socket.
3. The supervisor reports `stopping`, cancels active SSH proxies, and asks Virtualization.framework to stop the VM.
4. It writes `stopped` on success, removes the control socket, and exits.
5. The command waits up to 35 seconds for the supervisor socket to disappear.

If no supervisor is reachable, the command reports that the Project VM is not running.

### `viber restart`

Stops a running Project VM and starts it with a newly resolved Active Configuration.

```text
viber restart [START OPTIONS]
```

Step by step:

1. Perform normal signing, Project resolution, and launch locking.
2. If a supervisor is running, read its Active Configuration.
3. Refuse an `--image` value that differs from the image backing the existing Project disk.
4. Stop the running supervisor and VM.
5. Inherit unspecified values from the previous Active Configuration.
6. Apply explicitly requested CPU, RAM, network, and mount changes.
7. Start a new supervisor launch and wait for `ready`.
8. Print the new SSH target.

If no VM is running, `restart` follows the normal start path.

### `viber repair`

Offline-reinstalls the stable Guest Launcher into the current Project disk.

```text
viber repair
```

Step by step:

1. Sign/re-exec the binary when required.
2. Resolve the current Project and verify its disk is a compatible regular file owned by that Project ID.
3. Acquire the supervisor lock; repair refuses to run while the Project VM is active.
4. Build or reuse the cached Maintenance kernel/initramfs.
5. Boot a transient Maintenance VM with the Project disk attached.
6. Discover and mount the target partition.
7. Reinstall the current Guest Launcher and systemd unit.
8. Sync, unmount, publish validated Maintenance success, and power off.

`repair` refreshes Viber's launcher integration. It is not an interactive recovery console and does not run provisioning scripts or replace the Project disk.

### `viber rekey`

Assigns a new Project identity to the current directory.

```text
viber rekey
```

Step by step:

1. Canonicalize the current directory and locate its existing authoritative identity when present.
2. Refuse to rekey while the old identity's supervisor socket or VM ownership lock is active.
3. Generate a new random 128-bit Project ID.
4. Create new private host-state directories and a new authoritative registry record.
5. Atomically replace `.viber/project-id` with the new ID.
6. Print the assigned ID.

Use this for an intentional copy of a Project whose marker conflicts with the original. The new identity gets independent host state, disk, keys, logs, and supervisor lifecycle on its next start.

### `viber provision`

Builds or replaces a reusable template explicitly.

```text
viber provision [--base NAME|PATH] [--image NAME] [--replace]
                [--cpus N] [--ram MB] [@built-in|SCRIPT]...
```

Step by step:

1. Sign/re-exec the binary when required.
2. Acquire an exclusive lock for the destination template name.
3. Refuse an existing template unless `--replace` is present.
4. Resolve the base:
   - omitted: pinned official Debian nocloud image;
   - `NAME`: an existing compatible Viber template;
   - a value containing `/`: a canonical local raw-disk path.
5. Resolve each script argument:
   - `@name`: a built-in script other than the implicit `base` script;
   - any other value: a bounded UTF-8 local script file.
6. Copy the base to a temporary sparse 100 GiB disk.
7. Run the Maintenance boot to install the Guest Launcher.
8. Run the normal provisioning boot with `base` first, followed by scripts in command-line order.
9. Require launch-ID-validated success and a stopped VM.
10. Atomically publish `<image>.raw` and its compatibility metadata.
11. Print the resulting template path.

Defaults:

- image: `default`
- CPUs: `2`
- RAM: `2048` MB
- scripts: only the implicit `base` script for an explicit `viber provision` invocation with no script arguments

Current built-ins:

- `@claude` — install Anthropic Claude
- `@codex` — install OpenAI Codex
- `@gemini` — install Google Gemini
- `@pi` — install Earendil Pi
- `@rust` — install Rust with sccache

The automatic first-use `default` template includes all current built-ins. An explicit `viber provision` includes only the built-ins or files named by the user, after the mandatory `base` script.

`--replace` replaces only the named reusable template after the new temporary disk succeeds. It does not replace existing Project disks created from an older version of that template.

### `viber --help` / `viber -h`

Prints command usage plus the built-in provisioning-script list. Help takes precedence whenever `--help` or `-h` appears in the arguments.

### `viber --version`

Prints the Viber repository URL and build provenance: Git SHA and deterministic build date when available.

### `viber __supervise` (internal)

`__supervise <project-root> <pending-plan>` is the detached internal process spawned by `start` and `restart`. It is not a user-facing command. It owns the Project VM lock, control socket, VM object, SSH listener, VSOCK proxies, state transitions, and shutdown sequence.

## Connecting after start

`viber` prints a command similar to:

```text
ssh -F '~/.local/state/viber/projects/<project-id>/ssh/ssh_config' 'viber-<project-id>'
```

Run that exact command to connect. The generated config supplies the loopback port, root user, private client key, strict host-key pin, and forwarding policy. Closing the SSH client leaves the supervisor and VM running.

## Common operational sequences

### Inspect before starting

```text
viber plan
viber start
```

### Change CPU, RAM, or network

```text
viber restart --cpus 4 --ram 8192 --network vznat
```

Unspecified settings inherit from the previous Active Configuration.

### Add a custom mount

```text
viber restart --mount /absolute/host/path:/workspace:read-write
```

Custom mounts are combined with default mounts unless `--no-default-mounts` is also supplied.

### Diagnose a failure

```text
viber status
viber logs
```

For template-provisioning failures, inspect the newest directory under:

```text
~/.cache/viber/provision-failures/
```

### Refresh launcher integration

```text
viber stop
viber repair
viber start
```

### Stop explicitly

```text
viber stop
```

The Project disk and Active Configuration remain available for the next start.

## Safety and trust boundaries

- There is no serial console or serial-command fallback.
- Control shares are read-only in the guest; status shares are separately writable.
- Every guest status is bounded, strictly parsed, and validated against the current launch ID.
- A recovered provisioning success is never accepted while the VM is still running.
- Project disks and templates carry compatibility metadata and fail closed on missing or mismatched ownership.
- SSH is key-only, loopback-only on the host, and protected by strict host-key pinning.
- Explicit Active Configuration changes are rejected while a VM is running; use `restart`.
- Existing Project disks are not implicitly replaced by changing a template or passing another image name.
