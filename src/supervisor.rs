use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{
        fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use objc2_virtualization::VZVirtualMachineState;

use crate::{
    atomic_file::{PRIVATE_FILE_MODE, atomic_write, read_bounded_regular},
    guest_contract::{self, GuestState},
    launch_plan::ResolvedLaunchPlan,
    project::{HostStore, Project, ProjectLock},
    ssh::{self, SshTarget},
    stream_proxy::{ProxyConnection, ProxyPool},
    vm::{self, ProjectVm},
};

const CONTROL_LIMIT: u64 = 64 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(180);
const CLIENT_WAIT_TIMEOUT: Duration = Duration::from_secs(210);
const PROXY_LIMIT: usize = 64;
const VSOCK_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
static TERMINATE: AtomicBool = AtomicBool::new(false);

struct Connection {
    proxy: ProxyConnection<TcpStream, UnixStream>,
    _vsock_lifetime: vm::VsockConnectionLifetime,
}

impl Connection {
    fn cancel(&self) {
        self.proxy.cancel();
    }

    fn is_finished(&self) -> bool {
        self.proxy.is_finished()
    }
}

pub fn socket_status(project: &Project) -> io::Result<String> {
    request(&project.paths.socket, "status")
}

pub fn request(socket: &Path, command: &str) -> io::Result<String> {
    if command.len() > 128 || !command.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return Err(invalid("invalid supervisor command"));
    }
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(command.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut output = Vec::new();
    stream.take(CONTROL_LIMIT + 1).read_to_end(&mut output)?;
    if output.len() as u64 > CONTROL_LIMIT {
        return Err(invalid("supervisor response exceeds limit"));
    }
    let text =
        String::from_utf8(output).map_err(|_| invalid("supervisor response is not UTF-8"))?;
    if let Some(message) = text.strip_prefix("error: ") {
        return Err(io::Error::other(message.trim_end()));
    }
    Ok(text)
}

pub fn wait_for_ready(project: &Project, initial_state: &str) -> io::Result<String> {
    let expected_launch = state_field(initial_state, "launch_id")
        .ok_or_else(|| invalid("supervisor state has no launch ID"))?
        .to_owned();
    let deadline = Instant::now() + CLIENT_WAIT_TIMEOUT;
    loop {
        match socket_status(project) {
            Ok(state) => {
                require_same_launch(&state, &expected_launch)?;
                match state_field(&state, "state") {
                    Some("ready") => {
                        revalidate_ready(project, &state)?;
                        return Ok(state);
                    }
                    Some("failed") => {
                        return Err(io::Error::other(format!(
                            "Project VM setup failed; run `viber logs`\n{state}"
                        )));
                    }
                    _ => {}
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for the existing Project VM launch",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn revalidate_ready(project: &Project, state: &str) -> io::Result<()> {
    if state_field(state, "state") != Some("ready") {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Project VM is not ready",
        ));
    }
    let expected_launch =
        state_field(state, "launch_id").ok_or_else(|| invalid("ready state has no launch ID"))?;
    let current = socket_status(project)?;
    require_same_launch(&current, expected_launch)?;
    if state_field(&current, "state") != Some("ready")
        || state_field(&current, "port") != state_field(state, "port")
    {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Project VM readiness changed while publishing its SSH target",
        ));
    }
    Ok(())
}

pub fn stale_fallback_state(state: &str) -> String {
    if state_field(state, "state") != Some("ready") {
        return state.to_owned();
    }
    state
        .lines()
        .map(|line| match line.split_once('=') {
            Some(("state", _)) => "state=unavailable".to_owned(),
            Some(("message", _)) => "message=stale-supervisor-unavailable".to_owned(),
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

pub fn spawn_and_wait(project: &Project, pending_plan: &Path) -> io::Result<String> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(executable);
    command
        .arg("__supervise")
        .arg(&project.root)
        .arg(pending_plan)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let deadline = Instant::now() + CLIENT_WAIT_TIMEOUT;
    let mut observed_launch: Option<String> = None;
    loop {
        match socket_status(project) {
            Ok(state) if state_field(&state, "state") == Some("ready") => {
                if let Some(expected) = &observed_launch {
                    require_same_launch(&state, expected)?;
                }
                revalidate_ready(project, &state)?;
                return Ok(state);
            }
            Ok(state) if state_field(&state, "state") == Some("failed") => {
                return Err(io::Error::other(format!(
                    "Project VM setup failed; run `viber logs`\n{state}"
                )));
            }
            Ok(state) => {
                if let Some(launch) = state_field(&state, "launch_id") {
                    if let Some(expected) = &observed_launch {
                        require_same_launch(&state, expected)?;
                    } else {
                        observed_launch = Some(launch.to_owned());
                    }
                }
            }
            Err(_) => {
                if let Some(status) = child.try_wait()? {
                    let persisted = read_state(project).unwrap_or_default();
                    return Err(io::Error::other(format!(
                        "supervisor exited with {status}; run `viber logs`\n{persisted}"
                    )));
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for Project VM readiness; run `viber status` and `viber logs`",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn stop_and_wait(project: &Project) -> io::Result<()> {
    match request(&project.paths.socket, "stop") {
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Project VM is not running",
            ));
        }
        Err(error) => return Err(error),
    }
    let deadline = Instant::now() + Duration::from_secs(35);
    while Instant::now() < deadline {
        if UnixStream::connect(&project.paths.socket).is_err() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "timed out waiting for supervisor shutdown",
    ))
}

pub fn read_state(project: &Project) -> io::Result<String> {
    String::from_utf8(read_bounded_regular(&project.paths.state, CONTROL_LIMIT)?)
        .map_err(|_| invalid("persisted state is not UTF-8"))
}

pub fn read_logs(project: &Project) -> io::Result<String> {
    let mut output = String::new();
    for name in [
        "supervisor.log",
        "viber-usernet.log",
        "guest-status",
        "guest-setup.log",
        "guest-vsock.log",
    ] {
        let path = project.paths.logs.join(name);
        match read_bounded_regular(&path, guest_contract::MAX_LOG_BYTES) {
            Ok(bytes) => {
                output.push_str(&format!("===== {name} =====\n"));
                output.push_str(&escape_untrusted_log(&bytes));
                if !output.ends_with('\n') {
                    output.push('\n');
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if output.is_empty() {
        output.push_str("No logs have been persisted for this Project.\n");
    }
    Ok(output)
}

pub fn target_from_state(project: &Project, state: &str) -> io::Result<SshTarget> {
    if state_field(state, "state") != Some("ready") {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Project VM is not ready",
        ));
    }
    let port: u16 = state_field(state, "port")
        .ok_or_else(|| invalid("ready state has no port"))?
        .parse()
        .map_err(|_| invalid("ready state has invalid port"))?;
    Ok(SshTarget {
        alias: project.id.ssh_alias(),
        config: project.paths.ssh_dir.join("ssh_config"),
        known_hosts: project.paths.ssh_dir.join("known_hosts"),
        port,
    })
}

pub fn run(project_root: &Path, pending_plan: &Path) -> io::Result<()> {
    install_signal_handlers();
    let store = HostStore::discover()?;
    let project = store.resolve(project_root, false)?;
    let _lock = ProjectLock::try_acquire(&project.paths.lock)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "another supervisor owns this Project VM",
        )
    })?;
    let plan = ResolvedLaunchPlan::read(pending_plan)?;
    validate_plan(&project, &plan)?;
    crate::project::require_compatible_disk_for(&project.paths.disk_metadata, project.id.as_str())?;
    let control_listener = bind_control_socket(&project)?;
    let ssh_listener = ssh::bind_loopback()?;
    ssh_listener.set_nonblocking(true)?;
    let port = ssh_listener.local_addr()?.port();
    let identity = ssh::ensure_client_identity(&project.paths, &project.id)?;
    let launch_id = guest_contract::new_launch_id()?;
    guest_contract::prepare_runtime_control(
        &project.paths.control_dir,
        &project.paths.status_dir,
        &plan,
        &launch_id,
        &identity.public_key,
    )?;
    plan.write(&project.paths.active_plan)?;
    write_state(
        &project,
        "starting",
        &launch_id,
        Some(port),
        "waiting-for-guest",
    )?;
    log_line(
        &project,
        &format!("starting launch {launch_id} on loopback port {port}"),
    );

    let result = (|| {
        let helper = HostStore::cache_dir()?.join("viber-usernet");
        let network = plan
            .network
            .prepare(&helper, Some(&project.paths.logs))
            .map_err(|error| io::Error::other(error.to_string()))?;
        let vm = ProjectVm::create(
            &plan,
            &project.paths.control_dir,
            &project.paths.status_dir,
            &project.paths.efi_variables,
            network,
        )?;
        supervise_vm(
            &project,
            &plan,
            &launch_id,
            port,
            identity,
            control_listener,
            ssh_listener,
            vm,
        )
    })();
    let _ = fs::remove_file(&project.paths.socket);
    if let Err(error) = &result {
        let _ = write_state(
            &project,
            "failed",
            &launch_id,
            Some(port),
            "supervisor-failed",
        );
        log_line(&project, &format!("supervisor failed: {error}"));
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn supervise_vm(
    project: &Project,
    _plan: &ResolvedLaunchPlan,
    launch_id: &str,
    port: u16,
    identity: ssh::SshIdentity,
    control: UnixListener,
    ssh_listener: TcpListener,
    vm: ProjectVm,
) -> io::Result<()> {
    vm.start().inspect_err(|_| {
        let _ = write_state(project, "failed", launch_id, Some(port), "vm-start-failed");
    })?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let status = loop {
        vm::pump_run_loop();
        if TERMINATE.load(Ordering::Relaxed) || service_control(&control, project, launch_id, port)?
        {
            let _ = write_state(
                project,
                "stopping",
                launch_id,
                Some(port),
                "startup-stop-requested",
            );
            vm.stop()?;
            write_state(project, "stopped", launch_id, None, "stopped")?;
            return Ok(());
        }
        match guest_contract::parse_status(&project.paths.status_dir.join("status"), launch_id) {
            Ok(status) if matches!(status.state, GuestState::Ready | GuestState::Failed) => {
                break status;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                persist_guest_artifacts(project);
                let _ = vm.stop();
                write_state(
                    project,
                    "failed",
                    launch_id,
                    Some(port),
                    "invalid-guest-status",
                )?;
                return Err(error);
            }
        }
        let state = vm.state();
        if matches!(
            state,
            VZVirtualMachineState::Stopped | VZVirtualMachineState::Error
        ) {
            persist_guest_artifacts(project);
            write_state(
                project,
                "failed",
                launch_id,
                Some(port),
                "guest-stopped-during-setup",
            )?;
            return Err(io::Error::other("guest stopped during setup"));
        }
        if Instant::now() >= deadline {
            persist_guest_artifacts(project);
            let _ = vm.stop();
            write_state(
                project,
                "failed",
                launch_id,
                Some(port),
                "guest-setup-timeout",
            )?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "guest setup timed out",
            ));
        }
    };
    persist_guest_artifacts(project);
    if status.state == GuestState::Failed {
        let _ = vm.stop();
        write_state(
            project,
            "failed",
            launch_id,
            Some(port),
            "guest-setup-failed",
        )?;
        return Err(io::Error::other(format!(
            "guest setup failed in phase {}; run `viber logs`",
            status.phase
        )));
    }
    let target = match ssh::pin_and_render_target(
        &project.paths,
        &project.id,
        &identity,
        port,
        &status.host_keys,
    ) {
        Ok(target) => target,
        Err(error) => {
            let _ = vm.stop();
            return Err(error);
        }
    };
    let pool = ProxyPool::new(PROXY_LIMIT)?;
    let mut connections = Vec::new();
    if let Err(error) = verify_proxy_ready(&vm, &ssh_listener, &pool, &mut connections, port) {
        persist_guest_artifacts(project);
        for connection in &connections {
            connection.cancel();
        }
        let _ = vm.stop();
        return Err(error);
    }
    write_state(project, "ready", launch_id, Some(port), "ready")?;
    log_line(project, &ssh::render_target_summary(&target));

    let mut stopping = false;
    while !stopping {
        vm::pump_run_loop();
        stopping = TERMINATE.load(Ordering::Relaxed)
            || match service_control(&control, project, launch_id, port) {
                Ok(stop) => stop,
                Err(error) => {
                    for connection in &connections {
                        connection.cancel();
                    }
                    let _ = vm.stop();
                    return Err(error);
                }
            };
        if let Err(error) = accept_proxies(&vm, &ssh_listener, &pool, &mut connections) {
            for connection in &connections {
                connection.cancel();
            }
            let _ = vm.stop();
            return Err(error);
        }
        connections.retain(|connection| !connection.is_finished());
        let state = vm.state();
        if matches!(
            state,
            VZVirtualMachineState::Stopped | VZVirtualMachineState::Error
        ) {
            write_state(project, "stopped", launch_id, None, "guest-stopped")?;
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    write_state(project, "stopping", launch_id, Some(port), "stop-requested")?;
    for connection in &connections {
        connection.cancel();
    }
    let stop = vm.stop();
    write_state(
        project,
        if stop.is_ok() { "stopped" } else { "failed" },
        launch_id,
        None,
        if stop.is_ok() {
            "stopped"
        } else {
            "stop-failed"
        },
    )?;
    stop
}

fn verify_proxy_ready(
    vm: &ProjectVm,
    listener: &TcpListener,
    pool: &ProxyPool,
    connections: &mut Vec<Connection>,
    port: u16,
) -> io::Result<()> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(ssh::verify_ssh_banner(port, Duration::from_secs(30)));
    });
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        vm::pump_run_loop();
        accept_proxies(vm, listener, pool, connections)?;
        match receiver.try_recv() {
            Ok(result) => return result,
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(io::Error::other("SSH readiness worker disconnected"));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "SSH proxy readiness timed out",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn accept_proxies(
    vm: &ProjectVm,
    listener: &TcpListener,
    pool: &ProxyPool,
    connections: &mut Vec<Connection>,
) -> io::Result<()> {
    // Accept at most one client per supervisor tick so a loopback flood cannot
    // starve lifecycle control or multiply bounded vsock connection waits.
    if pool.at_capacity() {
        return Ok(());
    }
    let (tcp, address) = match listener.accept() {
        Ok(value) => value,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if !address.ip().is_loopback() {
        return Ok(());
    }
    tcp.set_nonblocking(false)?;
    let vsock = match vm.connect_vsock(guest_contract::GUEST_VSOCK_PORT, VSOCK_CONNECT_TIMEOUT) {
        Ok(vsock) => vsock,
        // The guest was ready when the target was published, but an individual
        // connection can still race shutdown. Drop that client and service
        // lifecycle control again rather than failing or blocking the supervisor.
        Err(_) => return Ok(()),
    };
    let (descriptor, lifetime) = vsock.into_parts();
    let stream = UnixStream::from(descriptor);
    stream.set_nonblocking(false)?;
    match pool.start(tcp, stream) {
        Ok(proxy) => connections.push(Connection {
            proxy,
            _vsock_lifetime: lifetime,
        }),
        Err(crate::stream_proxy::StartError::AtCapacity) => {}
        Err(crate::stream_proxy::StartError::Io(error)) => return Err(error),
    }
    Ok(())
}

fn service_control(
    listener: &UnixListener,
    project: &Project,
    launch_id: &str,
    port: u16,
) -> io::Result<bool> {
    let mut stop = false;
    loop {
        let (mut stream, _) = match listener.accept() {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut line = String::new();
        match BufReader::new(stream.try_clone()?)
            .take(129)
            .read_line(&mut line)
        {
            Ok(count) if count <= 128 && line.ends_with('\n') => {
                match line.trim_end_matches(['\r', '\n']) {
                    "status" => {
                        let state = read_state(project)?;
                        stream.write_all(state.as_bytes())?;
                    }
                    "stop" => {
                        stream.write_all(b"ok\n")?;
                        stop = true;
                    }
                    _ => stream.write_all(b"error: unsupported control command\n")?,
                }
            }
            _ => stream.write_all(b"error: malformed control request\n")?,
        }
    }
    if stop {
        write_state(project, "stopping", launch_id, Some(port), "stop-requested")?;
    }
    Ok(stop)
}

fn bind_control_socket(project: &Project) -> io::Result<UnixListener> {
    match fs::symlink_metadata(&project.paths.socket) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&project.paths.socket)?,
        Ok(_) => {
            return Err(invalid(
                "supervisor socket path is occupied by a non-socket",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&project.paths.socket)?;
    fs::set_permissions(&project.paths.socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn validate_plan(project: &Project, plan: &ResolvedLaunchPlan) -> io::Result<()> {
    if plan.project_id != project.id.as_str()
        || plan.project_root != project.root
        || plan.disk != project.paths.disk
    {
        return Err(invalid(
            "pending launch plan does not match the authoritative Project registry",
        ));
    }
    Ok(())
}

fn write_state(
    project: &Project,
    state: &str,
    launch_id: &str,
    port: Option<u16>,
    message: &str,
) -> io::Result<()> {
    if !state.bytes().all(|byte| byte.is_ascii_lowercase())
        || !message
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_lowercase())
    {
        return Err(invalid("unsafe state value"));
    }
    let body = format!(
        "version=1\npid={}\nstate={state}\nlaunch_id={launch_id}\nport={}\nmessage={message}\n",
        std::process::id(),
        port.map_or_else(String::new, |value| value.to_string())
    );
    atomic_write(&project.paths.state, body.as_bytes(), PRIVATE_FILE_MODE)
}

fn escape_untrusted_log(bytes: &[u8]) -> String {
    let mut output = String::new();
    for byte in bytes {
        match byte {
            b'\n' | b'\t' | b' '..=b'~' => output.push(char::from(*byte)),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(output, "\\x{byte:02x}");
            }
        }
    }
    output
}

fn require_same_launch(state: &str, expected_launch: &str) -> io::Result<()> {
    if state_field(state, "launch_id") == Some(expected_launch) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Project VM launch changed while waiting for readiness",
        ))
    }
}

fn state_field<'a>(state: &'a str, key: &str) -> Option<&'a str> {
    state
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn persist_guest_artifacts(project: &Project) {
    for (name, source) in [
        ("guest-status", project.paths.status_dir.join("status")),
        (
            "guest-setup.log",
            project.paths.status_dir.join("setup.log"),
        ),
        (
            "guest-vsock.log",
            project.paths.status_dir.join("vsock.log"),
        ),
    ] {
        if let Ok(bytes) = read_bounded_regular(&source, guest_contract::MAX_LOG_BYTES) {
            let _ = atomic_write(&project.paths.logs.join(name), &bytes, PRIVATE_FILE_MODE);
        }
    }
}

fn open_log(path: &Path) -> io::Result<fs::File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid("log path is not a regular file"));
    }
    if file.metadata()?.len() >= guest_contract::MAX_LOG_BYTES {
        file.set_len(0)?;
    }
    file.set_permissions(fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(file)
}

fn log_line(project: &Project, message: &str) {
    if let Ok(mut file) = open_log(&project.paths.logs.join("supervisor.log")) {
        let _ = writeln!(file, "{message}");
    }
}

extern "C" fn signal_handler(_: libc::c_int) {
    TERMINATE.store(true, Ordering::Relaxed);
}
fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            signal_handler as *const () as libc::sighandler_t,
        );
    }
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_fields_are_exact() {
        let state = "state=readyish\nmessage=state=ready\nport=22\n";
        assert_eq!(state_field(state, "state"), Some("readyish"));
        assert_eq!(state_field(state, "port"), Some("22"));
    }

    #[test]
    fn persisted_ready_state_is_labeled_unavailable_without_a_socket() {
        let stale = stale_fallback_state(
            "version=1\nstate=ready\nlaunch_id=00112233445566778899aabbccddeeff\nmessage=ready\n",
        );
        assert!(stale.contains("state=unavailable\n"));
        assert!(stale.contains("message=stale-supervisor-unavailable\n"));
        assert!(!stale.contains("state=ready\n"));
    }

    #[test]
    fn control_commands_are_narrow() {
        assert!(request(Path::new("/nonexistent"), "STATUS").is_err());
        assert!(request(Path::new("/nonexistent"), "status;stop").is_err());
    }
}
