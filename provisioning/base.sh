#!/bin/bash
# Base provisioning script that installs mise-en-place and sets up VM disk.
set -euxo pipefail

image_history=/root/viber-image-history.txt
base_first_run=false
if [[ ! -e "${image_history}" ]]; then
  base_first_run=true
fi

# Image history predates native SSH and is not proof that the runtime contract's
# dependencies are present. Keep a separately versioned prerequisite marker so
# old external bases are upgraded idempotently instead of silently skipped.
native_ssh_marker=/var/lib/viber/native-ssh-prerequisites-v1
if [[ ! -e "${native_ssh_marker}" ]]; then
  echo 'Acquire::http::Timeout "2";' >/etc/apt/apt.conf.d/99timeout
  echo 'Acquire::https::Timeout "2";' >>/etc/apt/apt.conf.d/99timeout
  echo 'Acquire::Retries "2";' >>/etc/apt/apt.conf.d/99timeout
  apt update
  apt install --no-install-recommends --yes bash openssh-server socat systemd util-linux
  install -d -m 0755 "$(dirname "${native_ssh_marker}")"
  touch "${native_ssh_marker}"
fi

{
  if [[ -s "${image_history}" ]]; then
    echo
  fi
  echo '===== viber provision ====='
  printf 'provisioned_at_utc: %s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  printf 'image: %s\n' "${VIBER_PROVISION_IMAGE:-unknown}"
  printf 'base: %s\n' "${VIBER_PROVISION_BASE:-unknown}"
  printf 'viber_git_sha: %s\n' "${VIBER_GIT_SHA:-unknown}"
  printf 'viber_build_date: %s\n' "${VIBER_BUILD_DATE:-unknown}"
  echo 'scripts:'
  if [[ -n "${VIBER_PROVISION_SCRIPTS:-}" ]]; then
    while IFS= read -r script; do
      printf '  - %s\n' "${script}"
    done <<<"${VIBER_PROVISION_SCRIPTS}"
  fi
} >>"${image_history}"

if [[ "${base_first_run}" != true ]]; then
  exit 0
fi

# Don't wait too long for slow mirrors.
echo 'Acquire::http::Timeout "2";' | tee /etc/apt/apt.conf.d/99timeout
echo 'Acquire::https::Timeout "2";' | tee -a /etc/apt/apt.conf.d/99timeout
echo 'Acquire::Retries "2";' | tee -a /etc/apt/apt.conf.d/99timeout

apt update

##########################################################
# Use debian fast-forward so we get newer package versions

apt install --no-install-recommends --update --yes ca-certificates gnupg debian-keyring wget

mkdir -p /usr/share/debian-fastforward/pgp-keys

wget https://deb.fastforward.debian.net/debian-fastforward/project/pgp/fastforward-debian-13-trixie-signing-key.pub -O /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg
wget https://deb.fastforward.debian.net/debian-fastforward/project/pgp/fastforward-debian-13-trixie-signing-key.pub.sig -O /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg.sig

gpg --keyring /usr/share/keyrings/debian-keyring.gpg --keyring /usr/share/keyrings/debian-maintainers.gpg --verify /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg.sig
rm -f /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg.sig

gpg --import /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg
rm -f /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg
gpg -o /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg --export 2BDDB08FA13971B749E4A221F93CF7F4CEBEC933

sh -c 'cat > /etc/apt/sources.list.d/debian-fastforward.sources << EOF
# /etc/apt/sources.list.d/debian-fastforward.sources

Types: deb
URIs: https://deb.fastforward.debian.net/debian-fastforward
Suites: trixie-fastforward trixie-fastforward-security trixie-fastforward-updates trixie-fastforward-backports
Components: main contrib non-free non-free-firmware
PDiffs: no
Signed-By: /usr/share/debian-fastforward/pgp-keys/deb.fastforward.debian.net.gpg
EOF'

sh -c 'cat > /etc/apt/preferences.d/debian-fastforward.pref << EOF
# /etc/apt/preferences.d/debian-fastforward.pref

Package: *
Pin: release n=trixie-fastforward
Pin-Priority: 990

Package: *
Pin: release n=trixie-fastforward-security
Pin-Priority: 990

Package: *
Pin: release n=trixie-fastforward-updates
Pin-Priority: 990

Package: *
Pin: release n=trixie-fastforward-backports
Pin-Priority: 990
EOF'

apt full-upgrade --update --yes

##########################################################
# End of debian fast forward

apt install --no-install-recommends --yes \
  cloud-guest-utils \
  build-essential \
  pkg-config \
  libssl-dev \
  curl \
  git \
  tmux \
  ripgrep \
  openssh-server \
  socat

# Expand disk partition
growpart /dev/vda 1

# Expand filesystem
resize2fs /dev/vda1

# Set hostname to "viber" so it's clear that you're inside the VM.
hostnamectl set-hostname viber

# Enable true color support in interactive shells.
echo "export COLORTERM=truecolor" >>.bashrc

# Project VMs outlive SSH connections. Do not install logout-triggered shutdown
# or console-specific history/terminal workarounds.
rm -f .bash_logout

# Templates must never share an SSH server identity. A Project VM creates and
# pins its own host keys during runtime setup.
rm -f /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub

# Install Mise
curl https://mise.run | sh
echo 'eval "$(~/.local/bin/mise activate bash)"' >>.bashrc

export PATH="$HOME/.local/bin:$PATH"
eval "$(mise activate bash)"

mkdir -p .config/mise/

cat >.config/mise/config.toml <<MISE
    [settings]
    # Always use the venv created by uv, if available in directory
    python.uv_venv_auto = true

    # Trust everything by default, since we're already in a VM sandbox
    trusted_config_paths = ["/"]

    experimental = true

    [tools]
    uv = "latest"
    node = "latest"

MISE

touch .config/mise/mise.lock
mise install
