use std::{
    fs,
    io::{self, BufRead, BufReader, Read},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[cfg(test)]
use std::io::Write;

use crate::{
    atomic_file::{PRIVATE_FILE_MODE, atomic_write, ensure_private_dir, read_bounded_regular},
    guest_contract::validate_ssh_public_key,
    project::{ProjectId, ProjectPaths},
};

const MAX_KEY_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug)]
pub struct SshIdentity {
    pub private_key: PathBuf,
    pub public_key: String,
}

#[derive(Clone, Debug)]
pub struct SshTarget {
    pub alias: String,
    pub config: PathBuf,
    pub known_hosts: PathBuf,
    pub port: u16,
}

pub fn ensure_client_identity(paths: &ProjectPaths, id: &ProjectId) -> io::Result<SshIdentity> {
    ensure_private_dir(&paths.ssh_dir)?;
    let private = paths.ssh_dir.join("id_ed25519");
    let public = paths.ssh_dir.join("id_ed25519.pub");
    if !private.exists() || !public.exists() {
        if private.exists() || public.exists() {
            return Err(invalid("incomplete SSH client identity; run `viber rekey`"));
        }
        let temporary = paths
            .ssh_dir
            .join(format!(".id_ed25519.tmp-{}", std::process::id()));
        let mut temporary_public_os = temporary.as_os_str().to_os_string();
        temporary_public_os.push(".pub");
        let temporary_public = PathBuf::from(temporary_public_os);
        let status = Command::new("/usr/bin/ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                &format!("viber-{}", id.as_str()),
                "-f",
            ])
            .arg(&temporary)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .status()?;
        if !status.success() {
            let _ = fs::remove_file(&temporary);
            let _ = fs::remove_file(&temporary_public);
            return Err(io::Error::other("ssh-keygen failed"));
        }
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &private)?;
        fs::rename(&temporary_public, &public)?;
    }
    let private_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&private)?;
    if !private_file.metadata()?.file_type().is_file() {
        return Err(invalid("client private key is not a regular file"));
    }
    private_file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let public_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&public)?;
    let public_metadata = public_file.metadata()?;
    if !public_metadata.file_type().is_file() || public_metadata.len() > MAX_KEY_BYTES {
        return Err(invalid("client public key is not a bounded regular file"));
    }
    public_file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let mut public_bytes = Vec::with_capacity(public_metadata.len() as usize);
    public_file
        .take(MAX_KEY_BYTES + 1)
        .read_to_end(&mut public_bytes)?;
    if public_bytes.len() as u64 > MAX_KEY_BYTES {
        return Err(invalid("client public key exceeds its bound"));
    }
    let public_key =
        String::from_utf8(public_bytes).map_err(|_| invalid("client public key is not UTF-8"))?;
    let fields: Vec<_> = public_key.split_ascii_whitespace().collect();
    if fields.len() < 2 {
        return Err(invalid("invalid client public key"));
    }
    let public_key = format!("{} {}", fields[0], fields[1]);
    validate_ssh_public_key(&public_key)?;
    Ok(SshIdentity {
        private_key: private,
        public_key,
    })
}

pub fn pin_and_render_target(
    paths: &ProjectPaths,
    id: &ProjectId,
    identity: &SshIdentity,
    port: u16,
    host_keys: &[String],
) -> io::Result<SshTarget> {
    if port == 0 || host_keys.is_empty() || host_keys.len() > 8 {
        return Err(invalid("invalid SSH target inputs"));
    }
    let alias = id.ssh_alias();
    let known_hosts = paths.ssh_dir.join("known_hosts");
    let mut pin = String::new();
    for key in host_keys {
        pin.push_str(&format!("{} {}\n", alias, validate_ssh_public_key(key)?));
    }
    if known_hosts.exists() {
        let current = read_bounded_regular(&known_hosts, 64 * 1024)?;
        if current != pin.as_bytes() {
            return Err(invalid(
                "Project SSH host key changed; refusing connection. Inspect `viber logs`; do not delete the pin unless the disk was intentionally replaced.",
            ));
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&known_hosts)?;
        file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    } else {
        atomic_write(&known_hosts, pin.as_bytes(), PRIVATE_FILE_MODE)?;
    }
    let config = paths.ssh_dir.join("ssh_config");
    let body = format!(
        "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User root\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile none\n  HostKeyAlias {alias}\n  StrictHostKeyChecking yes\n  UpdateHostKeys no\n  ForwardAgent no\n  ForwardX11 no\n  ForwardX11Trusted no\n",
        ssh_quote_path(&identity.private_key)?,
        ssh_quote_path(&known_hosts)?
    );
    atomic_write(&config, body.as_bytes(), PRIVATE_FILE_MODE)?;
    Ok(SshTarget {
        alias,
        config,
        known_hosts,
        port,
    })
}

pub fn bind_loopback() -> io::Result<TcpListener> {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
    let address = listener.local_addr()?;
    if address.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err(invalid("SSH listener is not loopback-only"));
    }
    Ok(listener)
}

pub fn verify_ssh_banner(port: u16, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut last = None;
    while Instant::now() < deadline {
        match TcpStream::connect_timeout(&address, Duration::from_millis(500)) {
            Ok(mut stream) => {
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                match read_ssh_identification(&mut stream) {
                    Ok(()) => return Ok(()),
                    Err(error) => last = Some(error),
                }
            }
            Err(error) => last = Some(error),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "timed out waiting for SSH banner: {}",
            last.map_or_else(|| "no connection".into(), |e| e.to_string())
        ),
    ))
}

fn read_ssh_identification(stream: &mut TcpStream) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    for _ in 0..8 {
        let mut line = Vec::new();
        let count = reader.by_ref().take(256).read_until(b'\n', &mut line)?;
        if count == 0 {
            return Err(invalid("guest closed before sending an SSH banner"));
        }
        if !line.ends_with(b"\n") {
            return Err(invalid("guest SSH banner line exceeds limit"));
        }
        if line.starts_with(b"SSH-2.0-") {
            return Ok(());
        }
    }
    Err(invalid("guest returned an invalid SSH banner"))
}

pub fn render_target_summary(target: &SshTarget) -> String {
    format!(
        "Project VM ready\nssh -F {} {}",
        shell_quote_argument(&target.config.to_string_lossy()),
        shell_quote_argument(&target.alias)
    )
}

fn ssh_quote_path(path: &Path) -> io::Result<String> {
    let value = path
        .to_str()
        .ok_or_else(|| invalid("OpenSSH paths must be UTF-8"))?;
    if value.contains(['\n', '\r', '\0']) {
        return Err(invalid("unsafe OpenSSH path"));
    }
    Ok(format!(
        "\"{}\"",
        value
            .replace('%', "%%")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    ))
}

fn shell_quote_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_probe_accepts_fragmented_identification() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut unexpected_client_data = [0_u8; 64];
            match stream.read(&mut unexpected_client_data) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                result => panic!("probe sent client data before the server banner: {result:?}"),
            }
            stream.write_all(b"SSH-").unwrap();
            std::thread::sleep(Duration::from_millis(25));
            stream.write_all(b"2.0-OpenSSH_test\r\n").unwrap();
        });

        verify_ssh_banner(port, Duration::from_secs(1)).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn config_has_strict_pinning_and_no_agent() {
        let root = std::env::temp_dir().join(format!("viber-ssh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let id = ProjectId::parse("00112233445566778899aabbccddeeff").unwrap();
        let paths = crate::project::HostStore { root: root.clone() }.paths(&id);
        for path in [&paths.root, &paths.ssh_dir] {
            fs::create_dir_all(path).unwrap();
        }
        let identity = SshIdentity {
            private_key: paths.ssh_dir.join("key with space"),
            public_key: "ssh-ed25519 AAAABBBBCCCCDDDDEEEEFFFF".into(),
        };
        let target = pin_and_render_target(
            &paths,
            &id,
            &identity,
            22022,
            &["ssh-ed25519 AAAABBBBCCCCDDDDEEEEFFFF".into()],
        )
        .unwrap();
        let config = fs::read_to_string(target.config).unwrap();
        for required in [
            "StrictHostKeyChecking yes",
            "GlobalKnownHostsFile none",
            "UpdateHostKeys no",
            "ForwardAgent no",
            "IdentitiesOnly yes",
        ] {
            assert!(config.contains(required));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_escapes_percent_tokens_and_summary_is_shell_quoted() {
        assert_eq!(
            ssh_quote_path(Path::new("/tmp/%h key")).unwrap(),
            "\"/tmp/%%h key\""
        );
        let summary = render_target_summary(&SshTarget {
            alias: "viber-safe".into(),
            config: PathBuf::from("/tmp/config with ' quote"),
            known_hosts: PathBuf::new(),
            port: 22,
        });
        assert!(summary.contains("'/tmp/config with '\\'' quote'"));
        assert!(summary.ends_with("'viber-safe'"));
    }

    #[test]
    fn existing_pin_cannot_be_replaced() {
        let root = std::env::temp_dir().join(format!("viber-pin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let id = ProjectId::parse("ffeeddccbbaa99887766554433221100").unwrap();
        let paths = crate::project::HostStore { root: root.clone() }.paths(&id);
        fs::create_dir_all(&paths.ssh_dir).unwrap();
        let identity = SshIdentity {
            private_key: paths.ssh_dir.join("key"),
            public_key: "ssh-ed25519 AAAABBBBCCCCDDDDEEEEFFFF".into(),
        };
        pin_and_render_target(
            &paths,
            &id,
            &identity,
            22,
            &["ssh-ed25519 AAAABBBBCCCCDDDDEEEEFFFF".into()],
        )
        .unwrap();
        assert!(
            pin_and_render_target(
                &paths,
                &id,
                &identity,
                22,
                &["ssh-ed25519 ZZZZYYYYXXXXWWWWVVVVUUUU".into()]
            )
            .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }
}
