# Port forwarding plan

This document is a design/feasibility plan only. It does not implement port forwarding.

## Current state

Viber is a Rust CLI that boots a Debian guest on macOS with Apple Virtualization.
The relevant existing code is:

- `src/main.rs`
  - `parse_cli` owns CLI parsing and boundary validation.
  - `create_vm_configuration` attaches either `VZNATNetworkDeviceAttachment` or a `VZFileHandleNetworkDeviceAttachment` backed by vmnet-helper.
  - `OutputMonitor`, `spawn_login_actions_thread`, and `run_vm` drive the serial login/actions flow.
- `src/networking.rs`
  - `NetworkMode::{VmnetNat, VmnetBridged, VzNat}` models the network mode.
  - `NetworkMode::prepare` starts `vendor/vmnet-helper` for vmnet NAT/bridged and returns a marker for VZNAT.
  - `VmnetHelperProcess::wait_until_ready` reads the helper's first stdout line and currently discards it.
- `readme.md`
  - Documents `--network [nat | vznat | <bridge interface>]`.
  - Roadmap already mentions forwarding ports from host to guest.
- `vendor/vmnet-helper/docs/integration.md` and `vendor/vmnet-helper/docs/architecture.md`
  - vmnet-helper emits one JSON line with addresses such as `vmnet_start_address` and `vmnet_subnet_mask`.
  - shared mode uses `vmnet_start_address` as the gateway address.

## Proposed feature shape

Use one forwarding mechanism:

```text
--forward [HOST_BIND:]HOST_PORT:GUEST_PORT
```

Examples:

```text
--forward 8080:80
--forward 127.0.0.1:8080:80
--forward 0.0.0.0:8080:80
```

Meaning:

```text
host HOST_BIND:HOST_PORT -> guest GUEST_IP:GUEST_PORT
```

Defaults and limits:

- Default `HOST_BIND` is `127.0.0.1`.
- TCP only for the first implementation.
- Traffic is bidirectional after the TCP connection is established; the forwarding direction only says where Viber listens.
- Do not add `--reverse-forward` initially.
- Guest-to-host access should be documented as direct network access: the guest connects to the host/gateway IP when the network mode allows it.
- UDP, guest-side `localhost` listeners, SSH, socat, and guest helper daemons are future work.

## Feasibility matrix

| Network mode | `--forward` feasibility | Notes |
| --- | --- | --- |
| `nat` / vmnet shared | Feasible. Discover guest IPv4, listen on host bind address, proxy to guest. | Best first path. vmnet-helper JSON can validate subnet/gateway data, but serial guest IP discovery plus a probe is enough to start. |
| bridged vmnet (`--network en0`) | Feasible when LAN routing/firewall permits host to reach the guest DHCP address. | No reverse proxy is needed; guest-to-host traffic should use the host's LAN IP directly. |
| `vznat` | Best-effort. Current code exposes no Apple VZNAT port-map or address API, so discover guest IP via serial and probe host-to-guest reachability. | Fail clearly if the guest IP cannot be reached from the host. |

## Address discovery

### Guest IPv4

For all modes, discover the guest IPv4 after serial login and before user-provided `--send` / `--script` actions:

1. Send a hidden shell command over the existing serial path.
2. Print unique begin/end markers.
3. Query `ip -4 -o addr` and the default route.
4. Parse the marked output into `Ipv4Addr` values.
5. Reject loopback/link-local/empty results.
6. Probe `GUEST_IP:GUEST_PORT` before declaring the forward ready.

The current `OutputMonitor::wait_for` only waits for text and consumes the buffer. A future implementation should add the smallest capture helper needed to read text between markers.

### vmnet helper data

For vmnet NAT/bridged, `VmnetHelperProcess::wait_until_ready` could return parsed helper info instead of discarding the JSON. This is useful for diagnostics and validating NAT subnet expectations, but the first forwarding implementation can avoid depending on it by using guest discovery and a TCP reachability probe.

### VZNAT

There is no useful address API in the current code path beyond `VZNATNetworkDeviceAttachment::new()`. Treat VZNAT as probe-driven:

1. Discover guest IP from inside the guest.
2. Try a short TCP connect probe to `GUEST_IP:GUEST_PORT`.
3. If the probe fails, fail the forwarding setup with a clear VZNAT-specific message.

## Runtime design

1. Parse repeatable `--forward` flags in `parse_cli` into one narrow domain type:
   - `PortForward { host_bind: IpAddr, host_port: u16, guest_port: u16 }`
2. Carry the specs through `CliArgs` into `run_vm`.
3. Start the VM as today.
4. Run existing built-in login/setup actions.
5. Discover guest IPv4 before user login actions.
6. Start forwarding listeners.
7. Print concise mappings, e.g.:
   - `host 127.0.0.1:8080 -> guest 192.168.105.2:80`
8. Then run user-provided `--send`, `--script`, and `--expect` actions.
9. On VM stop/error, shut down listeners and proxy threads.

Use `std::net::{TcpListener, TcpStream}` and threads. No async runtime or new dependency is needed for this feature.

## Validation and errors

Validate at the CLI boundary:

- ports must be non-zero `u16` values;
- `HOST_PORT:GUEST_PORT` defaults to `127.0.0.1:HOST_PORT:GUEST_PORT`;
- invalid address/port syntax is rejected before boot;
- duplicate listen sockets are rejected before boot when detectable;
- default host bind is `127.0.0.1`, not `0.0.0.0`;
- `0.0.0.0` is allowed only when explicitly requested and should be documented as host-LAN exposed;
- privileged ports may fail on bind and should report the underlying OS error;
- IPv4-only is acceptable for the first implementation because guest discovery is IPv4-focused.

Treat guest serial output as untrusted input: parse once, validate into narrow types, then pass typed values around.

## Guest-to-host access

Do not implement a separate reverse-forwarding feature initially.

For most uses the guest can connect out directly:

- vmnet NAT: use the vmnet gateway/host address, commonly `192.168.105.1` unless configured otherwise.
- bridged: use the host's LAN IP on the bridged interface.
- VZNAT: discover the guest default gateway and document that this mode is best-effort.

Add a separate guest-side listener only if users specifically need `localhost:GUEST_PORT` inside the guest to proxy to a host service.

## Edge cases to cover

- invalid CLI specs;
- duplicate/conflicting host listen ports;
- privileged host ports;
- host bind `0.0.0.0` exposure;
- no usable network when forwarding is requested;
- guest IP missing, changing, or not ready yet;
- guest service not listening yet;
- VZNAT reachability probe fails;
- host firewall prompts or blocked inbound connections;
- multiple simultaneous forwards;
- TCP client disconnects halfway through proxying;
- VM shutdown while connections are active;
- listener/proxy thread cleanup on normal exit and error exit.

## Affected files

Minimum implementation files:

- `src/main.rs`
  - Add `--forward` specs to `CliArgs` and `parse_cli`.
  - Split built-in login/setup actions from user actions so hidden discovery and forwarder startup happen before user actions.
  - Add guest output capture between serial markers.
  - Add forwarding lifecycle around `run_vm`.
- `src/networking.rs`
  - Optional: parse and retain vmnet-helper JSON for diagnostics/subnet validation.
  - Not required for the first cut if guest discovery plus reachability probes are enough.
- `readme.md`
  - Document `--forward`, default bind security, guest-to-host direct access, and mode limitations.

No `src/provision.sh` change is needed.

## Staged implementation

1. Add parsing/types/tests for `--forward`.
2. Add serial output capture and guest IPv4 discovery.
3. Add a small blocking TCP proxy with clean shutdown.
4. Wire host-to-guest forwarding for `nat`.
5. Add bridged and VZNAT reachability probes with clear failure messages.
6. Update `readme.md`.
7. Optional later: retain vmnet-helper JSON for better diagnostics.
8. Optional later: add reverse/guest-side listener only if direct guest-to-host access is not enough.

## Test and verification plan

Automated checks that do not need a real VM:

- unit tests for `--forward` parsing;
- unit tests for serial marker output parsing;
- loopback TCP proxy test using local listeners;
- `cargo test` and `cargo check`.

Manual macOS smoke tests:

- `--network nat --forward 8080:80` reaches a guest service at `http://127.0.0.1:8080`;
- `--network nat --forward 0.0.0.0:8080:80` exposes the guest service on host LAN interfaces when firewall allows it;
- repeat with a bridged interface such as `en0`;
- repeat with `--network vznat`, expecting either success or a clear probe failure;
- confirm listeners stop when the VM exits.

## Risks

- VZNAT is opaque in the current code and may not allow reliable host-to-guest forwarding.
- Bridged mode depends on LAN routing and firewall settings outside Viber's control.
- Guest IP discovery over serial can be brittle if command output changes.
- Guest-to-host direct access may be enough for most users, but not for tools that require a guest-local `localhost` port.
