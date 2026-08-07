use std::{fs, io, path::Path};

use crate::{
    atomic_file::{PRIVATE_FILE_MODE, atomic_write, ensure_private_dir, read_bounded_regular},
    launch_plan::ResolvedLaunchPlan,
};

pub const CONTRACT_VERSION: u32 = 1;
pub const LAUNCHER_VERSION: u32 = 1;
pub const USER_SHARE_TAG: &str = "viber-shares-v1";
pub const CONTROL_SHARE_TAG: &str = "viber-control-v1";
pub const STATUS_SHARE_TAG: &str = "viber-status-v1";
pub const GUEST_VSOCK_PORT: u32 = 2200;
pub const MAX_STATUS_BYTES: u64 = 256 * 1024;
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuestState {
    Starting,
    Ready,
    Success,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestStatus {
    pub launch_id: String,
    pub state: GuestState,
    pub phase: String,
    pub exit_code: Option<u16>,
    pub host_keys: Vec<String>,
    pub message: Option<String>,
}

pub fn new_launch_id() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(crate::atomic_file::hex_encode(&bytes))
}

pub fn prepare_runtime_control(
    control: &Path,
    status: &Path,
    plan: &ResolvedLaunchPlan,
    launch_id: &str,
    authorized_key: &str,
) -> io::Result<()> {
    validate_launch_id(launch_id)?;
    let mut share_tags = std::collections::HashSet::new();
    for share in &plan.shares {
        if !share_tags.insert(share_tag(&share.host)) {
            return Err(invalid("duplicate or colliding host share"));
        }
        let guest = share
            .guest
            .to_str()
            .ok_or_else(|| invalid("guest share path is not UTF-8"))?;
        if !share.guest.is_absolute() || guest.contains(['\n', '\r', '\t', '\0', '\\']) {
            return Err(invalid("unsafe guest share path"));
        }
    }
    ensure_private_dir(control)?;
    reset_status_dir(status)?;
    atomic_write(
        &control.join("launch.env"),
        render_launch_env(plan, launch_id).as_bytes(),
        PRIVATE_FILE_MODE,
    )?;
    atomic_write(
        &control.join("authorized_key"),
        format!("{}\n", validate_ssh_public_key(authorized_key)?).as_bytes(),
        PRIVATE_FILE_MODE,
    )?;
    atomic_write(
        &control.join("entrypoint"),
        runtime_entrypoint().as_bytes(),
        0o700,
    )?;
    Ok(())
}

pub fn prepare_maintenance_control(
    control: &Path,
    status: &Path,
    launch_id: &str,
) -> io::Result<()> {
    validate_launch_id(launch_id)?;
    ensure_private_dir(control)?;
    reset_status_dir(status)?;
    atomic_write(
        &control.join("maintenance.env"),
        format!("VIBER_CONTRACT_VERSION={CONTRACT_VERSION}\nVIBER_LAUNCH_ID={launch_id}\n")
            .as_bytes(),
        PRIVATE_FILE_MODE,
    )?;
    atomic_write(
        &control.join("guest-launcher"),
        guest_launcher().as_bytes(),
        0o700,
    )?;
    atomic_write(
        &control.join("viber-guest-launcher.service"),
        guest_launcher_unit().as_bytes(),
        PRIVATE_FILE_MODE,
    )?;
    Ok(())
}

pub fn prepare_provision_control(
    control: &Path,
    status: &Path,
    launch_id: &str,
    metadata: &[(&str, &str)],
    scripts: &[(String, String)],
) -> io::Result<()> {
    validate_launch_id(launch_id)?;
    ensure_private_dir(control)?;
    reset_status_dir(status)?;
    let mut env = format!(
        "VIBER_CONTRACT_VERSION={CONTRACT_VERSION}\nVIBER_LAUNCH_ID={launch_id}\nVIBER_MODE=provision\n"
    );
    for (key, value) in metadata {
        let mut key_bytes = key.bytes();
        let safe_key = key_bytes
            .next()
            .is_some_and(|byte| byte == b'_' || byte.is_ascii_uppercase())
            && key_bytes
                .all(|byte| byte == b'_' || byte.is_ascii_uppercase() || byte.is_ascii_digit());
        // Newlines are intentional for list-valued metadata and remain inside the
        // single-quoted shell value emitted below. Reject bytes that could obscure
        // line boundaries or cannot be represented in a shell environment.
        if !safe_key || value.contains(['\r', '\0']) {
            return Err(invalid("unsafe provisioning metadata"));
        }
        env.push_str(&format!("{key}={}\n", shell_quote(value)));
    }
    atomic_write(
        &control.join("launch.env"),
        env.as_bytes(),
        PRIVATE_FILE_MODE,
    )?;
    let scripts_dir = control.join("scripts");
    ensure_private_dir(&scripts_dir)?;
    let mut order = String::new();
    for (index, (name, content)) in scripts.iter().enumerate() {
        if scripts.len() > 128 || content.len() > 16 * 1024 * 1024 {
            return Err(invalid("provisioning scripts exceed bounds"));
        }
        let file = format!("{index:03}.sh");
        atomic_write(&scripts_dir.join(&file), content.as_bytes(), 0o700)?;
        order.push_str(&format!("{}\t{}\n", file, sanitize_status_text(name, 200)?));
    }
    atomic_write(
        &control.join("scripts.order"),
        order.as_bytes(),
        PRIVATE_FILE_MODE,
    )?;
    atomic_write(
        &control.join("entrypoint"),
        provisioning_entrypoint().as_bytes(),
        0o700,
    )?;
    Ok(())
}

pub fn parse_status(path: &Path, expected_launch_id: &str) -> io::Result<GuestStatus> {
    validate_launch_id(expected_launch_id)?;
    let bytes = read_bounded_regular(path, MAX_STATUS_BYTES)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid("guest status is not UTF-8"))?;
    // Shell publishers may append more than one final newline. Ignore only
    // trailing line separators; blank lines inside the record remain invalid.
    let text = text.trim_end_matches('\n');
    let mut seen = std::collections::HashSet::new();
    let mut version = None;
    let mut launch_id = None;
    let mut state = None;
    let mut phase = None;
    let mut exit_code = None;
    let mut message = None;
    let mut host_keys = Vec::new();
    for line in text.lines() {
        if line.len() > 8192 {
            return Err(invalid("guest status line exceeds limit"));
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("malformed guest status"))?;
        if key != "host_key" && !seen.insert(key) {
            return Err(invalid("duplicate guest status field"));
        }
        match key {
            "version" => {
                version = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| invalid("invalid status version"))?,
                )
            }
            "launch_id" => {
                validate_launch_id(value)?;
                launch_id = Some(value.to_owned());
            }
            "state" => {
                state = Some(match value {
                    "starting" => GuestState::Starting,
                    "ready" => GuestState::Ready,
                    "success" => GuestState::Success,
                    "failed" => GuestState::Failed,
                    _ => return Err(invalid("invalid guest state")),
                })
            }
            "phase" => phase = Some(sanitize_status_text(value, 256)?),
            "exit_code" => {
                exit_code = Some(value.parse().map_err(|_| invalid("invalid exit code"))?)
            }
            "host_key" => {
                if host_keys.len() >= 8 {
                    return Err(invalid("too many host keys"));
                }
                let key = validate_ssh_public_key(value)?.to_owned();
                if host_keys.contains(&key) {
                    return Err(invalid("duplicate host key"));
                }
                host_keys.push(key);
            }
            "message" => message = Some(sanitize_status_text(value, 1024)?),
            _ => return Err(invalid("unknown guest status field")),
        }
    }
    if version != Some(CONTRACT_VERSION) || launch_id.as_deref() != Some(expected_launch_id) {
        return Err(invalid("stale or incompatible guest status"));
    }
    Ok(GuestStatus {
        launch_id: launch_id.unwrap(),
        state: state.ok_or_else(|| invalid("status state missing"))?,
        phase: phase.ok_or_else(|| invalid("status phase missing"))?,
        exit_code,
        host_keys,
        message,
    })
}

pub fn read_bounded_guest_log(path: &Path) -> io::Result<Vec<u8>> {
    read_bounded_regular(path, MAX_LOG_BYTES)
}

pub fn guest_launcher() -> &'static str {
    r#"#!/bin/sh
set -eu
PATH=/root/.local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
HOME=/root
export HOME
cd "$HOME"
STATUS=/run/viber/status
STATUS_SEQUENCE=0
VIBER_LAUNCH_ID=
launcher_log() { message="guest launcher setup failed with exit code $1"; printf '%s\n' "$message" > /var/log/viber-launcher-setup.log 2>/dev/null || true; printf '%s\n' "$message" > "$STATUS/setup.log" 2>/dev/null || true; }
launcher_status() { state=$1; phase=$2; shift 2; case "$state" in (starting) target="$STATUS/progress";; (*) target="$STATUS/status";; esac; STATUS_SEQUENCE=$((STATUS_SEQUENCE + 1)); temporary="$STATUS/status.launcher.$$.${STATUS_SEQUENCE}.tmp"; { printf 'version=1\nlaunch_id=%s\nstate=%s\nphase=%s\n' "$VIBER_LAUNCH_ID" "$state" "$phase"; [ "$#" -eq 0 ] || printf '%s\n' "$@"; } > "$temporary"; rm -f "$target"; mv "$temporary" "$target"; }
launcher_fail() { code=$?; trap - EXIT; launcher_log "$code"; case "$VIBER_LAUNCH_ID" in (????????????????????????????????) launcher_status failed launcher "exit_code=$code" "message=guest-launcher-failed" || true;; esac; sync || true; systemctl poweroff --no-block || poweroff -f || true; exit "$code"; }
trap launcher_fail EXIT
mkdir -p "$STATUS"
mountpoint -q "$STATUS" || mount -t virtiofs viber-status-v1 "$STATUS"
mkdir -p /run/viber/control
mountpoint -q /run/viber/control || mount -t virtiofs -o ro viber-control-v1 /run/viber/control
VIBER_LAUNCH_ID="$(sed -n 's/^VIBER_LAUNCH_ID=//p' /run/viber/control/launch.env 2>/dev/null || true)"
case "$VIBER_LAUNCH_ID" in (*[!0-9a-f]*|'') false;; esac
[ "${#VIBER_LAUNCH_ID}" = 32 ]
set -a
. /run/viber/control/launch.env
set +a
[ "${VIBER_CONTRACT_VERSION:-}" = 1 ]
[ -x /run/viber/control/entrypoint ]
STAGED=/var/lib/viber/staged
rm -rf "$STAGED"
mkdir -p "$STAGED"
chmod 0700 "$STAGED"
cp /run/viber/control/entrypoint "$STAGED/entrypoint"
chmod 0700 "$STAGED/entrypoint"
if [ "${VIBER_MODE:-}" = provision ]; then
  cp /run/viber/control/scripts.order "$STAGED/scripts.order"
  cp -R /run/viber/control/scripts "$STAGED/scripts"
  for script in "$STAGED"/scripts/*.sh; do
    [ -f "$script" ] || continue
    chmod 0700 "$script"
  done
fi
VIBER_STAGE_ROOT=$STAGED
export VIBER_STAGE_ROOT
launcher_status starting launcher
exec "$STAGED/entrypoint"
"#
}

pub fn guest_launcher_unit() -> &'static str {
    r#"[Unit]
Description=Viber Guest Launcher
DefaultDependencies=no
After=local-fs.target
Before=multi-user.target

[Service]
Type=oneshot
ExecStart=/usr/lib/viber/guest-launcher
RemainAfterExit=yes
StandardOutput=append:/var/log/viber-launcher.log
StandardError=append:/var/log/viber-launcher.log

[Install]
WantedBy=multi-user.target
"#
}

pub fn maintenance_init() -> &'static str {
    r#"#!/bin/busybox sh
set -eu
BB=/bin/busybox
VIBER_LAUNCH_ID=
STEP=early-boot
status() { { printf 'version=1\nlaunch_id=%s\nstate=%s\nphase=%s\n' "$VIBER_LAUNCH_ID" "$1" "$2"; shift 2; [ "$#" -eq 0 ] || printf '%s\n' "$@"; } > /status/status.tmp; $BB mv /status/status.tmp /status/status; }
fail() { code=$?; trap - EXIT; printf 'maintenance setup failed in %s with exit code %s\n' "$STEP" "$code" >> /status/setup.log 2>/dev/null || true; case "$VIBER_LAUNCH_ID" in (????????????????????????????????) status failed maintenance "exit_code=$code" "message=maintenance-$STEP" || true;; esac; $BB sync; $BB poweroff -f; }
trap fail EXIT
STEP=prepare-mounts
$BB mkdir -p /proc /sys /dev /control /status /target
STEP=mount-proc
$BB mount -t proc proc /proc
STEP=mount-sys
$BB mount -t sysfs sysfs /sys
STEP=mount-dev
$BB mount -t devtmpfs devtmpfs /dev
STEP=mount-status
$BB mount -t virtiofs viber-status-v1 /status
: > /status/setup.log
STEP=mount-control
$BB mount -t virtiofs -o ro viber-control-v1 /control
STEP=read-control
VIBER_LAUNCH_ID="$($BB sed -n 's/^VIBER_LAUNCH_ID=//p' /control/maintenance.env 2>/dev/null || true)"
case "$VIBER_LAUNCH_ID" in (*[!0-9a-f]*|'') false;; esac
[ "${#VIBER_LAUNCH_ID}" = 32 ]
. /control/maintenance.env
[ "${VIBER_CONTRACT_VERSION:-}" = 1 ]
STEP=load-virtio-blk
$BB modprobe virtio_blk >> /status/setup.log 2>&1
STEP=load-crc32c
$BB modprobe crc32c_generic >> /status/setup.log 2>&1
STEP=load-ext4
$BB modprobe ext4 >> /status/setup.log 2>&1
STEP=mount-target
TARGET_DEVICE=
attempt=0
while [ "$attempt" -lt 30 ]; do
  attempt=$((attempt + 1))
  for device in /dev/vd[a-z] /dev/vd[a-z][0-9]*; do
    [ -b "$device" ] || continue
    if $BB mount -t ext4 "$device" /target 2>> /status/setup.log; then
      if [ -f /target/etc/os-release ]; then
        TARGET_DEVICE=$device
        break 2
      fi
      $BB umount /target
    fi
  done
  $BB sleep 1
done
if [ -z "$TARGET_DEVICE" ]; then
  {
    printf '%s\n' '--- /proc/partitions ---'
    $BB cat /proc/partitions
    printf '%s\n' '--- /proc/modules ---'
    $BB cat /proc/modules
  } >> /status/setup.log 2>&1
  false
fi
STEP=install-launcher
$BB mkdir -p /target/usr/lib/viber /target/etc/systemd/system/multi-user.target.wants
$BB cp /control/guest-launcher /target/usr/lib/viber/guest-launcher
$BB chmod 0755 /target/usr/lib/viber/guest-launcher
STEP=install-service
$BB cp /control/viber-guest-launcher.service /target/etc/systemd/system/viber-guest-launcher.service
$BB ln -sf ../viber-guest-launcher.service /target/etc/systemd/system/multi-user.target.wants/viber-guest-launcher.service
STEP=sync-target
$BB sync
STEP=unmount-target
$BB umount /target
STEP=complete
status success maintenance
trap - EXIT
$BB poweroff -f
"#
}

fn runtime_entrypoint() -> &'static str {
    r#"#!/bin/bash
set -Eeuo pipefail
STATUS=/run/viber/status
STATUS_SEQUENCE=0
: > "$STATUS/setup.log"
exec >> "$STATUS/setup.log" 2>&1
status() { state=$1; phase=$2; shift 2; case "$state" in (starting) target="$STATUS/progress";; (*) target="$STATUS/status";; esac; STATUS_SEQUENCE=$((STATUS_SEQUENCE + 1)); temporary="$STATUS/status.runtime.$$.${STATUS_SEQUENCE}.tmp"; { printf 'version=1\nlaunch_id=%s\nstate=%s\nphase=%s\n' "$VIBER_LAUNCH_ID" "$state" "$phase"; printf '%s\n' "$@"; } > "$temporary"; rm -f "$target"; mv "$temporary" "$target"; }
fail() { code=$?; printf '%s\n' "runtime setup failed in ${phase:-unknown} with $code" >> "$STATUS/setup.log"; status failed "${phase:-runtime}" "exit_code=$code" "message=runtime-setup-failed"; sync; systemctl poweroff --no-block || true; exit "$code"; }
trap fail ERR
phase=mounts; status starting "$phase"
mkdir -p /mnt/viber-shares
mountpoint -q /mnt/viber-shares || mount -t virtiofs viber-shares-v1 /mnt/viber-shares
while IFS=$'\t' read -r tag guest mode; do
  [[ -n "$tag" && "$guest" = /* ]]
  mkdir -p "$guest"
  mount --bind "/mnt/viber-shares/$tag" "$guest"
  [[ "$mode" = ro ]] && mount -o remount,bind,ro "$guest"
done < <(printf '%b' "$VIBER_SHARES")
if [[ "$VIBER_DEFAULT_MOUNTS" = 1 ]]; then
  for hidden in .git .vibe .viber; do
    target="$VIBER_PROJECT_GUEST/$hidden"
    if [[ -d "$target" ]]; then mount -t tmpfs -o mode=000 tmpfs "$target"
    elif [[ -e "$target" ]]; then mount --bind /dev/null "$target"; mount -o remount,bind,ro "$target"
    fi
  done
fi
phase=identity
install -d -m 0755 /run/sshd
install -d -m 0700 /root/.ssh
install -m 0600 /run/viber/control/authorized_key /root/.ssh/authorized_keys
if [[ ! -f /etc/viber-project-id || "$(cat /etc/viber-project-id)" != "$VIBER_PROJECT_ID" ]]; then rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub; ssh-keygen -A; printf '%s\n' "$VIBER_PROJECT_ID" > /etc/viber-project-id; fi
cat > /etc/ssh/sshd_config.d/99-viber.conf <<'EOF'
Port 22
ListenAddress 127.0.0.1
PermitRootLogin prohibit-password
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
AuthenticationMethods publickey
GatewayPorts no
AllowTcpForwarding yes
AllowAgentForwarding no
X11Forwarding no
PermitUserEnvironment no
EOF
cat > /etc/systemd/system/viber-vsock-ssh.service <<'EOF'
[Unit]
After=ssh.service
Requires=ssh.service
[Service]
ExecStart=/usr/bin/socat VSOCK-LISTEN:2200,reuseaddr,fork,max-children=64 TCP:127.0.0.1:22
Restart=on-failure
KillMode=control-group
NoNewPrivileges=yes
StandardOutput=append:/run/viber/status/vsock.log
StandardError=append:/run/viber/status/vsock.log
[Install]
WantedBy=multi-user.target
EOF
printf 'if [[ $- == *i* && -n ${SSH_TTY:-} ]]; then cd -- %q; fi\n' "$VIBER_PROJECT_GUEST" > /etc/profile.d/viber-project.sh
sshd -t
systemctl daemon-reload
systemctl enable --now ssh.service viber-vsock-ssh.service
phase=ssh-readiness
exec 3<>/dev/tcp/127.0.0.1/22
IFS= read -r -t 5 ssh_banner <&3
[[ "$ssh_banner" = SSH-2.0-* ]]
exec 3>&-
phase=host-keys
mapfile -t keys < <(for key in /etc/ssh/ssh_host_*_key.pub; do awk '$1 == "ssh-ed25519" || $1 == "ecdsa-sha2-nistp256" || $1 == "ssh-rsa" {print $1 " " $2}' "$key"; done)
((${#keys[@]} > 0))
fields=(); for key in "${keys[@]}"; do fields+=("host_key=$key"); done
rm -rf -- "$VIBER_STAGE_ROOT"
status ready runtime "${fields[@]}"
trap - ERR
"#
}

fn provisioning_entrypoint() -> &'static str {
    r#"#!/bin/bash
set -Eeuo pipefail
STATUS=/run/viber/status
STATUS_SEQUENCE=0
PROVISION_LOG=/var/log/viber-provisioning.log
DEBIAN_FRONTEND=noninteractive
export DEBIAN_FRONTEND
: > "$PROVISION_LOG"
status() { state=$1; phase=$2; shift 2; case "$state" in (starting) target="$STATUS/progress";; (*) target="$STATUS/status";; esac; STATUS_SEQUENCE=$((STATUS_SEQUENCE + 1)); temporary="$STATUS/status.provision.$$.${STATUS_SEQUENCE}.tmp"; { printf 'version=1\nlaunch_id=%s\nstate=%s\nphase=%s\n' "$VIBER_LAUNCH_ID" "$state" "$phase"; printf '%s\n' "$@"; } > "$temporary"; rm -f "$target"; mv "$temporary" "$target"; }
fail() { code=$?; tail -c 1048576 "$PROVISION_LOG" > "$STATUS/setup.log" 2>/dev/null || true; status failed "${phase:-provision}" "exit_code=$code" "message=provisioning-failed"; sync; sleep 3; systemctl poweroff --no-block || true; exit "$code"; }
trap fail ERR
export VIBER_PROVISION_IMAGE VIBER_PROVISION_BASE VIBER_GIT_SHA VIBER_BUILD_DATE VIBER_PROVISION_SCRIPTS
while IFS=$'\t' read -r file name; do
  phase="script-$name"
  status starting "$phase"
  "$VIBER_STAGE_ROOT/scripts/$file" </dev/null >> "$PROVISION_LOG" 2>&1
done < "$VIBER_STAGE_ROOT/scripts.order"
rm -f "$PROVISION_LOG"
rm -rf -- "$VIBER_STAGE_ROOT"
rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub /etc/viber-project-id
sync
status success provision
# Keep the VM alive beyond one host poll interval so VirtioFS can expose the
# terminal record before the host observes shutdown.
sync
sleep 3
trap - ERR
systemctl poweroff --no-block
"#
}

fn render_launch_env(plan: &ResolvedLaunchPlan, launch_id: &str) -> String {
    let project_guest = format!(
        "/root/{}",
        plan.project_root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
    );
    let mut shares = String::new();
    for share in &plan.shares {
        let tag = share_tag(&share.host);
        shares.push_str(&format!(
            "{}\\t{}\\t{}\\n",
            tag,
            share.guest.display(),
            if share.read_only { "ro" } else { "rw" }
        ));
    }
    format!(
        "VIBER_CONTRACT_VERSION={CONTRACT_VERSION}\nVIBER_LAUNCH_ID={launch_id}\nVIBER_MODE=runtime\nVIBER_PROJECT_ID={}\nVIBER_PROJECT_GUEST={}\nVIBER_DEFAULT_MOUNTS={}\nVIBER_SHARES={}\n",
        plan.project_id,
        shell_quote(&project_guest),
        u8::from(plan.default_mounts),
        shell_quote(&shares)
    )
}

pub fn share_tag(path: &Path) -> String {
    let hash = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(5381_u64, |value, byte| {
            value.wrapping_mul(33).wrapping_add(u64::from(*byte))
        });
    format!("share_{hash:016x}")
}

fn reset_status_dir(path: &Path) -> io::Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    ensure_private_dir(path)
}

fn validate_launch_id(value: &str) -> io::Result<()> {
    if value.len() != 32
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(invalid("invalid launch ID"));
    }
    Ok(())
}

pub fn validate_ssh_public_key(value: &str) -> io::Result<&str> {
    if value.len() > 8192 || value.contains(['\r', '\n', '\0']) {
        return Err(invalid("invalid SSH key length"));
    }
    let fields: Vec<_> = value.split_ascii_whitespace().collect();
    if fields.len() != 2
        || !matches!(fields[0], "ssh-ed25519" | "ecdsa-sha2-nistp256" | "ssh-rsa")
        || fields[1].len() < 16
        || fields[1].len() > 8192
        || !fields[1]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err(invalid("invalid SSH public key"));
    }
    Ok(value)
}

fn sanitize_status_text(value: &str, maximum: usize) -> io::Result<String> {
    if value.is_empty()
        || value.len() > maximum
        || !value
            .bytes()
            .all(|b| b == b' ' || b == b'-' || b == b'_' || b == b'.' || b.is_ascii_alphanumeric())
    {
        return Err(invalid("unsafe status text"));
    }
    Ok(value.to_owned())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_rejects_stale_launch_and_hostile_keys() {
        let root = std::env::temp_dir().join(format!("viber-status-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("status");
        fs::write(&path, "version=1\nlaunch_id=00112233445566778899aabbccddeeff\nstate=ready\nphase=runtime\nhost_key=ssh-ed25519 AAAABBBBCCCCDDDDEEEEFFFF\n").unwrap();
        assert!(parse_status(&path, "ffeeddccbbaa99887766554433221100").is_err());
        assert!(parse_status(&path, "00112233445566778899aabbccddeeff").is_ok());
        fs::write(&path, "version=1\nlaunch_id=00112233445566778899aabbccddeeff\nstate=ready\nphase=runtime\nhost_key=ssh-ed25519 AAAA bad\n").unwrap();
        assert!(parse_status(&path, "00112233445566778899aabbccddeeff").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn status_accepts_trailing_blank_lines_but_rejects_internal_ones() {
        let root = std::env::temp_dir().join(format!(
            "viber-status-trailing-newlines-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("status");
        let launch_id = "00112233445566778899aabbccddeeff";
        fs::write(
            &path,
            format!("version=1\nlaunch_id={launch_id}\nstate=success\nphase=provision\n\n"),
        )
        .unwrap();
        assert_eq!(
            parse_status(&path, launch_id).unwrap().state,
            GuestState::Success
        );

        fs::write(
            &path,
            format!("version=1\n\nlaunch_id={launch_id}\nstate=success\nphase=provision\n"),
        )
        .unwrap();
        assert!(parse_status(&path, launch_id).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn boot_scripts_publish_early_failures_after_status_is_mountable() {
        let maintenance = maintenance_init();
        let mkdir = maintenance
            .find("mkdir -p /proc /sys /dev /control /status /target")
            .unwrap();
        assert!(mkdir < maintenance.find("mount -t proc").unwrap());
        assert!(
            maintenance.find("trap fail EXIT").unwrap()
                < maintenance
                    .find("mount -t virtiofs viber-status-v1 /status")
                    .unwrap()
        );
        assert!(
            maintenance
                .find("mount -t virtiofs viber-status-v1 /status")
                .unwrap()
                < maintenance.find("VIBER_CONTRACT_VERSION").unwrap()
        );
        assert!(maintenance.contains("status failed maintenance"));
        assert!(maintenance.contains("message=maintenance-$STEP"));
        assert!(maintenance.contains("STEP=mount-target"));
        assert!(maintenance.contains("STEP=install-launcher"));
        assert!(maintenance.contains("poweroff -f"));

        let launcher = guest_launcher();
        let trap = launcher.find("trap launcher_fail EXIT").unwrap();
        assert!(trap < launcher.find("mkdir -p").unwrap());
        assert!(trap < launcher.find("mountpoint -q").unwrap());
        assert!(
            launcher.find("viber-status-v1").unwrap() < launcher.find("viber-control-v1").unwrap()
        );
        assert!(
            launcher.find("viber-status-v1").unwrap()
                < launcher.find("VIBER_CONTRACT_VERSION").unwrap()
        );
        assert!(launcher.contains("$STATUS/setup.log"));
        assert!(launcher.contains("/var/log/viber-launcher-setup.log"));
        assert!(launcher.contains("systemctl poweroff --no-block || poweroff -f || true"));
        assert!(launcher.contains("launch_id=%s"));
        assert!(launcher.contains("launcher_status failed launcher"));
    }

    #[test]
    fn runtime_prepares_sshd_runtime_directory_and_preserves_diagnostics() {
        let runtime = runtime_entrypoint();
        let identity = runtime.find("phase=identity").unwrap();
        let runtime_directory = runtime.find("install -d -m 0755 /run/sshd").unwrap();
        let validation = runtime.find("sshd -t").unwrap();
        assert!(identity < runtime_directory);
        assert!(runtime_directory < validation);
        assert!(runtime.contains(": > \"$STATUS/setup.log\""));
        assert!(runtime.contains("exec >> \"$STATUS/setup.log\" 2>&1"));
        assert!(runtime.contains("StandardError=append:/run/viber/status/vsock.log"));
        assert!(runtime.contains("ExecStart=/usr/bin/socat VSOCK-LISTEN:2200"));
        assert!(runtime.contains("phase=ssh-readiness"));
        assert!(runtime.contains("/dev/tcp/127.0.0.1/22"));
        assert!(
            runtime.contains("runtime setup failed")
                && runtime.contains(">> \"$STATUS/setup.log\"")
        );
    }

    #[test]
    fn maintenance_preserves_module_and_block_diagnostics() {
        let maintenance = maintenance_init();
        assert!(
            maintenance
                .find("mount -t virtiofs viber-status-v1 /status")
                .unwrap()
                < maintenance.find("modprobe virtio_blk").unwrap()
        );
        assert!(maintenance.contains("modprobe virtio_blk >> /status/setup.log 2>&1"));
        assert!(maintenance.contains("modprobe crc32c_generic >> /status/setup.log 2>&1"));
        assert!(maintenance.contains("modprobe ext4 >> /status/setup.log 2>&1"));
        assert!(maintenance.contains("cat /proc/partitions"));
        assert!(maintenance.contains("cat /proc/modules"));
        assert!(maintenance.contains(">> /status/setup.log"));
    }

    #[test]
    fn maintenance_discovers_the_target_partition_with_a_bounded_mount_retry() {
        let maintenance = maintenance_init();
        assert!(!maintenance.contains("blkid -o value -s TYPE /dev/vda1"));
        assert!(maintenance.contains("while [ \"$attempt\" -lt 30 ]"));
        assert!(maintenance.contains("for device in /dev/vd[a-z] /dev/vd[a-z][0-9]*"));
        assert!(maintenance.contains("mount -t ext4 \"$device\" /target"));
        assert!(maintenance.contains("[ -f /target/etc/os-release ]"));
        assert!(maintenance.contains("umount /target"));
        assert!(maintenance.contains("if [ -z \"$TARGET_DEVICE\" ]; then"));
    }

    #[test]
    fn host_status_polling_is_backed_off_for_virtiofs_writers() {
        let provision = include_str!("provision.rs");
        assert!(
            provision.contains("const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(2)")
        );
        let wrapper = provision
            .split("fn wait_guest_status<F")
            .nth(1)
            .unwrap()
            .split("fn wait_guest_status_with_timing")
            .next()
            .unwrap();
        assert!(wrapper.contains("STATUS_POLL_INTERVAL,"));
        assert!(wrapper.contains("STATUS_STOP_GRACE,"));
        let wait = provision
            .split("fn wait_guest_status_with_timing")
            .nth(1)
            .unwrap()
            .split("fn status_error")
            .next()
            .unwrap();
        assert!(wait.contains("thread::sleep(poll_interval)"));
        assert!(wait.contains("guest_contract::parse_status"));
        assert!(wait.contains("io::ErrorKind::InvalidData"));
        assert!(!wait.contains("guest_contract::take_status"));
    }

    #[test]
    fn guest_status_updates_use_unique_temporaries_then_unlink_before_replacing() {
        for (script, role) in [
            (guest_launcher(), "launcher"),
            (runtime_entrypoint(), "runtime"),
            (provisioning_entrypoint(), "provision"),
        ] {
            assert!(script.contains("STATUS_SEQUENCE=0"));
            assert!(script.contains(&format!(
                "temporary=\"$STATUS/status.{role}.$$.${{STATUS_SEQUENCE}}.tmp\""
            )));
            assert!(script.contains("target=\"$STATUS/progress\""));
            assert!(script.contains("target=\"$STATUS/status\""));
            let remove = script.find("rm -f \"$target\"").unwrap();
            let rename = script.find("mv \"$temporary\" \"$target\"").unwrap();
            assert!(remove < rename);
            assert!(!script.contains("$STATUS/status.tmp"));
        }
    }

    #[test]
    fn guest_launcher_exports_persistent_local_tool_path() {
        let launcher = guest_launcher();
        let path = launcher
            .find("PATH=/root/.local/bin:/usr/sbin:/usr/bin:/sbin:/bin\nexport PATH")
            .unwrap();
        let execute = launcher.find("exec \"$STAGED/entrypoint\"").unwrap();
        assert!(path < execute);
    }

    #[test]
    fn guest_launcher_establishes_root_home_for_provisioning_scripts() {
        let launcher = guest_launcher();
        let home = launcher
            .find("HOME=/root\nexport HOME\ncd \"$HOME\"")
            .unwrap();
        let execute = launcher.find("exec \"$STAGED/entrypoint\"").unwrap();
        assert!(home < execute);
        assert!(
            provisioning_entrypoint()
                .contains("DEBIAN_FRONTEND=noninteractive\nexport DEBIAN_FRONTEND")
        );
    }

    #[test]
    fn guest_launcher_exports_control_environment_before_exec() {
        let launcher = guest_launcher();
        let allexport = launcher
            .find("set -a\n. /run/viber/control/launch.env")
            .unwrap();
        let disable = launcher.find("set +a").unwrap();
        let execute = launcher.find("exec \"$STAGED/entrypoint\"").unwrap();
        assert!(allexport < disable);
        assert!(disable < execute);
    }

    #[test]
    fn guest_launcher_publishes_startup_and_stages_control_executables() {
        let launcher = guest_launcher();
        assert!(launcher.contains("STAGED=/var/lib/viber/staged"));
        assert!(!launcher.contains("STAGED=/run/viber/staged"));
        let stage = launcher.find("cp /run/viber/control/entrypoint").unwrap();
        let startup = launcher.find("launcher_status starting launcher").unwrap();
        let execute = launcher.find("exec \"$STAGED/entrypoint\"").unwrap();
        assert!(stage < startup);
        assert!(startup < execute);
        assert!(launcher.contains("cp -R /run/viber/control/scripts \"$STAGED/scripts\""));
        let provision = provisioning_entrypoint();
        assert!(provision.contains("$VIBER_STAGE_ROOT/scripts.order"));
        assert!(provision.contains("$VIBER_STAGE_ROOT/scripts/$file"));
        assert!(
            provision.find("rm -rf -- \"$VIBER_STAGE_ROOT\"").unwrap()
                < provision.find("status success provision").unwrap()
        );
    }

    #[test]
    fn provisioning_preserves_the_maintenance_setup_log() {
        let provision = include_str!("provision.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(provision.contains("maintenance-setup-log"));
        assert!(provision.contains("maintenance-status/setup.log"));
    }

    #[test]
    fn provisioning_metadata_supports_newline_delimited_script_names() {
        let root =
            std::env::temp_dir().join(format!("viber-provision-metadata-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let control = root.join("control");
        let status = root.join("status");

        prepare_provision_control(
            &control,
            &status,
            "00000000000000000000000000000000",
            &[
                ("VIBER_SHA256", "abc123"),
                ("VIBER_PROVISION_SCRIPTS", "base\nextra"),
            ],
            &[],
        )
        .unwrap();

        let env = fs::read_to_string(control.join("launch.env")).unwrap();
        assert!(env.contains("VIBER_SHA256='abc123'\n"));
        assert!(env.contains("VIBER_PROVISION_SCRIPTS='base\nextra'\n"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn provisioning_failure_publishes_a_bounded_script_log() {
        let entrypoint = provisioning_entrypoint();
        assert!(entrypoint.contains("PROVISION_LOG=/var/log/viber-provisioning.log"));
        assert!(entrypoint.contains("tail -c 1048576 \"$PROVISION_LOG\" > \"$STATUS/setup.log\""));
        assert!(entrypoint.contains(">> \"$PROVISION_LOG\" 2>&1"));
    }

    #[test]
    fn provisioning_settles_terminal_status_before_poweroff() {
        let entrypoint = provisioning_entrypoint();
        let disk_sync = entrypoint.find("\nsync\nstatus success provision").unwrap();
        let success = entrypoint.find("status success provision").unwrap();
        let status_sync = entrypoint[success..].find("\nsync\n").unwrap() + success;
        let settle = entrypoint[status_sync..].find("sleep 3").unwrap() + status_sync;
        let poweroff = entrypoint.rfind("systemctl poweroff --no-block").unwrap();
        assert!(disk_sync < success);
        assert!(success < status_sync);
        assert!(status_sync < settle);
        assert!(settle < poweroff);
    }

    #[test]
    fn runtime_advertises_only_contract_supported_host_keys() {
        let runtime = runtime_entrypoint();
        assert!(runtime.contains("$1 == \"ssh-ed25519\""));
        assert!(runtime.contains("$1 == \"ecdsa-sha2-nistp256\""));
        assert!(runtime.contains("$1 == \"ssh-rsa\""));
        assert!(runtime.contains("((${#keys[@]} > 0))"));
    }

    #[test]
    fn ssh_accept_path_is_bounded_per_supervisor_tick() {
        let supervisor = include_str!("supervisor.rs");
        let function = supervisor
            .split("fn accept_proxies(")
            .nth(1)
            .unwrap()
            .split("\nfn service_control(")
            .next()
            .unwrap();
        assert!(!function.contains("loop {"));
        assert!(function.contains("if pool.at_capacity()"));
        assert!(function.contains("VSOCK_CONNECT_TIMEOUT"));
        assert_eq!(function.matches("set_nonblocking(false)").count(), 2);
    }

    #[test]
    fn production_target_and_provenance_are_source_gated() {
        let cargo = include_str!("../Cargo.toml");
        let library = include_str!("lib.rs");
        let main = include_str!("main.rs");
        let build = include_str!("../build.rs");
        let supported = "all(target_os = \"macos\", target_arch = \"aarch64\")";
        assert!(cargo.contains(supported));
        assert!(library.contains(supported));
        assert!(main.contains(supported));
        for variable in ["VIBER_GIT_SHA", "VIBER_BUILD_DATE", "SOURCE_DATE_EPOCH"] {
            assert!(build.contains(variable));
        }
        assert!(build.contains("cargo:rerun-if-env-changed={name}"));
        assert!(!build.contains("Command::new(\"date\")"));
        assert!(!build.contains("stub-viber-usernet"));
    }

    #[test]
    fn base_provisioning_has_a_versioned_native_ssh_prerequisite_gate() {
        let base = include_str!("../provisioning/base.sh");
        let marker = base
            .find("native-ssh-prerequisites-v1")
            .expect("versioned prerequisite marker");
        let legacy_skip = base
            .find("if [[ \"${base_first_run}\" != true ]]")
            .expect("legacy image-history skip");
        assert!(marker < legacy_skip);
        for package in ["openssh-server", "socat", "systemd", "util-linux"] {
            assert!(base[..legacy_skip].contains(package));
        }
    }

    #[test]
    fn launch_ids_and_keys_are_bounded() {
        assert!(validate_launch_id("short").is_err());
        assert!(validate_ssh_public_key("ssh-ed25519 AAAA\ncommand").is_err());
    }
}
