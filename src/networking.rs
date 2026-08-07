//! Viber's default NAT uses a bundled gVisor/Lima-style user-mode network stack.
//! The helper receives a connected VZ datagram fd and exits when Viber drops the liveness fd.

use std::{
    fs,
    io::{self, BufRead, BufReader, Read},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{net::UnixDatagram, process::CommandExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
};

#[cfg(all(target_os = "macos", target_arch = "aarch64", viber_bundled_usernet))]
const USERNET_HELPER: &[u8] = include_bytes!(env!("BUNDLED_USERNET_HELPER_PATH"));

const USERNET_HELPER_FD: RawFd = 3;
const USERNET_PARENT_LIVENESS_FD: RawFd = 4;
const USERNET_SENDBUF_BYTES: libc::c_int = 1024 * 1024;
const USERNET_RECVBUF_BYTES: libc::c_int = 1024 * 1024;
const USERNET_READY_MESSAGE: &str = "ready";

pub const USERNET_MAC_ADDRESS: &str = "5a:94:ef:e4:0c:df";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkMode {
    Nat,
    VzNat,
}

pub enum PreparedNetworkBackend {
    VzNat,
    Usernet {
        vm_socket_fd: Option<OwnedFd>,
        _liveness: OwnedFd,
        _helper: UsernetHelperProcess,
    },
}

impl NetworkMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Nat => "nat",
            Self::VzNat => "vznat",
        }
    }

    pub fn parse(value: &str) -> Result<Self, Box<dyn std::error::Error>> {
        match value {
            "nat" => Ok(Self::Nat),
            "vznat" => Ok(Self::VzNat),
            _ => Err(
                format!("Unsupported --network value '{value}'; expected 'nat' or 'vznat'").into(),
            ),
        }
    }

    pub fn prepare(
        &self,
        usernet_helper_path: &Path,
        log_path: Option<&Path>,
    ) -> Result<PreparedNetworkBackend, Box<dyn std::error::Error>> {
        match self {
            NetworkMode::VzNat => Ok(PreparedNetworkBackend::VzNat),
            NetworkMode::Nat => {
                ensure_usernet_helper_extracted(usernet_helper_path)?;

                let mut command = Command::new(usernet_helper_path);
                command
                    .arg("--fd")
                    .arg(USERNET_HELPER_FD.to_string())
                    .arg("--parent-liveness-fd")
                    .arg(USERNET_PARENT_LIVENESS_FD.to_string())
                    .arg("--mac")
                    .arg(USERNET_MAC_ADDRESS)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());

                let (vm_socket_fd, helper_socket_fd) = create_datagram_pair();
                let helper_raw_fd = helper_socket_fd.as_raw_fd();

                let (helper_liveness_read_fd, helper_liveness_write_fd) = crate::create_pipe();
                let helper_liveness_raw_fd = helper_liveness_read_fd.as_raw_fd();

                unsafe {
                    command.pre_exec(move || {
                        let fds = [
                            (helper_raw_fd, USERNET_HELPER_FD),
                            (helper_liveness_raw_fd, USERNET_PARENT_LIVENESS_FD),
                        ];

                        for (src_fd, dst_fd) in fds {
                            if libc::dup2(src_fd, dst_fd) == -1 {
                                return Err(io::Error::last_os_error());
                            }
                            if src_fd != dst_fd {
                                libc::close(src_fd);
                            }
                        }
                        Ok(())
                    });
                }

                let mut helper = UsernetHelperProcess {
                    child: command.spawn()?,
                };
                helper.wait_until_ready(log_path)?;

                Ok(PreparedNetworkBackend::Usernet {
                    vm_socket_fd: Some(vm_socket_fd),
                    _liveness: helper_liveness_write_fd,
                    _helper: helper,
                })
            }
        }
    }
}

fn configure_usernet_socket(fd: RawFd) {
    for (name, opt, value) in [
        ("SO_SNDBUF", libc::SO_SNDBUF, USERNET_SENDBUF_BYTES),
        ("SO_RCVBUF", libc::SO_RCVBUF, USERNET_RECVBUF_BYTES),
    ] {
        let status = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                opt,
                (&raw const value).cast::<libc::c_void>(),
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        if status != 0 {
            eprintln!(
                "Warning: failed to set {name} on usernet socket: {}",
                io::Error::last_os_error()
            );
        }
    }
}

fn create_datagram_pair() -> (OwnedFd, OwnedFd) {
    let (left, right) = UnixDatagram::pair().expect("Failed to create datagram pair");
    configure_usernet_socket(left.as_raw_fd());
    configure_usernet_socket(right.as_raw_fd());
    (left.into(), right.into())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64", viber_bundled_usernet))]
fn ensure_usernet_helper_extracted(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    match crate::atomic_file::read_bounded_regular(path, 128 * 1024 * 1024) {
        Ok(bytes) if bytes == USERNET_HELPER => {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            return Ok(());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    crate::atomic_file::atomic_write(path, USERNET_HELPER, 0o755)
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64", viber_bundled_usernet)))]
fn ensure_usernet_helper_extracted(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the bundled NAT helper is available only on aarch64 macOS",
    ))
}

pub struct UsernetHelperProcess {
    child: Child,
}

struct BoundedLog {
    file: fs::File,
    remaining: usize,
}

impl BoundedLog {
    fn create(path: &Path, maximum: usize) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(crate::atomic_file::PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        Ok(Self {
            file,
            remaining: maximum,
        })
    }
}

impl io::Write for BoundedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(bytes.len());
        }
        let count = bytes.len().min(self.remaining);
        self.file.write_all(&bytes[..count])?;
        self.remaining -= count;
        // Claim the whole input so io::copy keeps draining after the cap.
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl UsernetHelperProcess {
    fn wait_until_ready(
        &mut self,
        log_path: Option<&Path>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or("viber-usernet stdout was not captured")?;
        let mut reader = BufReader::new(stdout);
        let mut pollfd = libc::pollfd {
            fd: reader.get_ref().as_raw_fd(),
            events: libc::POLLIN | libc::POLLHUP,
            revents: 0,
        };

        let timeout_ms = 3000;
        let poll_result = unsafe { libc::poll(&raw mut pollfd, 1, timeout_ms) };
        if poll_result < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if poll_result == 0 {
            return Err("Timed out waiting for viber-usernet to become ready.".into());
        }

        let mut line = String::new();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            let status = self.child.wait()?;
            let stderr = self.read_stderr();

            return Err(format!(
                "viber-usernet exited before becoming ready ({}){}",
                match status.code() {
                    Some(code) => format!("exit code {code}"),
                    None => "terminated by signal".to_string(),
                },
                stderr
                    .filter(|stderr| !stderr.is_empty())
                    .map(|stderr| format!(": {stderr}"))
                    .unwrap_or_default(),
            )
            .into());
        }

        let line = line.trim_end_matches(&['\r', '\n'][..]);
        if line != USERNET_READY_MESSAGE {
            return Err(format!("viber-usernet sent unexpected ready line: {line:?}").into());
        }

        // Drain viber-usernet's stdout/stderr so OS pipe buffers don't fill up and block the helper.
        // Log stderr to a path, if one was provided.
        let mut stderr_sink = log_path
            .and_then(|dir| {
                crate::atomic_file::ensure_private_dir(dir).ok()?;
                BoundedLog::create(&dir.join("viber-usernet.log"), 1024 * 1024).ok()
            })
            .map(|file| Box::new(file) as Box<dyn io::Write + Send>)
            .unwrap_or_else(|| Box::new(io::sink()));

        std::thread::spawn(move || {
            let _ = io::copy(&mut reader, &mut io::sink());
        });
        if let Some(mut stderr) = self.child.stderr.take() {
            std::thread::spawn(move || {
                let _ = io::copy(&mut stderr, &mut stderr_sink);
            });
        }

        Ok(())
    }

    fn read_stderr(&mut self) -> Option<String> {
        let mut stderr = String::new();
        self.child.stderr.take()?.read_to_string(&mut stderr).ok()?;
        Some(stderr.trim().to_string())
    }
}
