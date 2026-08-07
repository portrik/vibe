use std::{
    borrow::Cow,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    atomic_file::{PRIVATE_FILE_MODE, atomic_write, ensure_private_dir, read_bounded_regular},
    cli::ProvisionOptions,
    guest_contract::{self, GuestState},
    launch_plan::{RequestedConstraints, ResolvedLaunchPlan},
    maintenance::MaintenanceBuilder,
    networking::NetworkMode,
    project::{self, HostStore, Project},
    vm::{self, MaintenanceVm, ProjectVm},
};

include!(concat!(env!("OUT_DIR"), "/provisioning.rs"));

const BASE_URL: &str = "https://cloud.debian.org/images/cloud/trixie/20260112-2355/debian-13-nocloud-arm64-20260112-2355.tar.xz";
const BASE_SHA512: &str = "6ab9be9e6834adc975268367f2f0235251671184345c34ee13031749fdfbf66fe4c3aafd949a2d98550426090e9ac645e79009c51eb0eefc984c15786570bb38";
const BASE_COMPRESSED_SIZE: u64 = 280_901_576;
const DISK_BYTES: u64 = 100 * 1024 * 1024 * 1024;
const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(180);
const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const STATUS_STOP_GRACE: Duration = Duration::from_secs(2);
const STATUS_CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STATUS_CLEANUP_GRACE: Duration = Duration::from_secs(10);
const PROVISION_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

pub fn provisioning_banner() -> String {
    let mut rows: Vec<_> = BUILTIN_PROVISION_SCRIPTS
        .iter()
        .filter(|script| script.name != "base")
        .map(|script| format!("  @{:<10} {}", script.name, script.description))
        .collect();
    rows.sort();
    format!("Built-in provisioning scripts:\n{}", rows.join("\n"))
}

pub fn ensure_project_disk(project: &Project, image: &str) -> io::Result<()> {
    if project.paths.disk.exists() {
        let metadata = fs::symlink_metadata(&project.paths.disk)?;
        if !metadata.file_type().is_file() {
            return Err(invalid("Project disk is not a regular file"));
        }
        project::require_compatible_disk_for(&project.paths.disk_metadata, project.id.as_str())?;
        return Ok(());
    }
    if project.paths.disk_metadata.exists() {
        return Err(invalid(
            "Project disk metadata exists without its disk; refusing implicit recovery",
        ));
    }
    let cache = HostStore::cache_dir()?;
    if image == "default" {
        ensure_default_template(&cache)?;
    }
    let (template, metadata) = template_paths(&cache, image);
    require_template(&template, &metadata)?;
    eprintln!("Creating Project VM disk from {}", template.display());
    copy_disk_atomic(&template, &project.paths.disk)?;
    if let Err(error) =
        project::write_compatible_disk_metadata(&project.paths.disk_metadata, Some(&project.id))
    {
        let _ = fs::remove_file(&project.paths.disk);
        return Err(error);
    }
    Ok(())
}

pub fn provision(options: &ProvisionOptions) -> io::Result<PathBuf> {
    let cache = HostStore::cache_dir()?;
    let _template_lock = crate::project::ProjectLock::try_acquire(
        &cache.join(format!(".template-{}.lock", options.image)),
    )?
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "another process is provisioning this template",
        )
    })?;
    let (output, metadata) = template_paths(&cache, &options.image);
    if output.exists() || metadata.exists() {
        if !options.replace {
            if output.exists() {
                require_template(&output, &metadata)?;
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("template '{}' already exists; use --replace", options.image),
            ));
        }
        if output.exists() {
            require_template(&output, &metadata)?;
        }
        if metadata.exists() && !output.exists() {
            return Err(invalid("template metadata exists without its disk"));
        }
    }
    let base = resolve_base(&cache, options.base.as_deref())?;
    let scripts = resolve_scripts(&options.scripts)?;
    build_template(
        &cache,
        &base,
        &output,
        &metadata,
        &options.image,
        &scripts,
        options.cpu_count,
        options.ram_mb,
        options.replace,
    )?;
    Ok(output)
}

pub fn repair(project: &Project) -> io::Result<()> {
    let metadata = fs::symlink_metadata(&project.paths.disk)?;
    if !metadata.file_type().is_file() {
        return Err(invalid("Project disk is not a regular file"));
    }
    project::require_compatible_disk_for(&project.paths.disk_metadata, project.id.as_str())?;
    let _lock =
        crate::project::ProjectLock::try_acquire(&project.paths.lock)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "Project VM is running; stop it before repair",
            )
        })?;
    inject_launcher(
        &HostStore::cache_dir()?,
        &project.paths.disk,
        &project.paths.control_dir,
        &project.paths.status_dir,
        2,
        2048,
    )
}

fn ensure_default_template(cache: &Path) -> io::Result<()> {
    let _template_lock =
        crate::project::ProjectLock::try_acquire(&cache.join(".template-default.lock"))?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another process is provisioning the default template",
                )
            })?;
    let (raw, metadata) = template_paths(cache, "default");
    if raw.exists() {
        return require_template(&raw, &metadata);
    }
    if metadata.exists() {
        return Err(invalid("default template metadata exists without its disk"));
    }
    let scripts: Vec<_> = BUILTIN_PROVISION_SCRIPTS
        .iter()
        .filter(|script| script.name != "base")
        .cloned()
        .collect();
    let base = ensure_base(cache)?;
    build_template(
        cache, &base, &raw, &metadata, "default", &scripts, 2, 2048, false,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_template(
    cache: &Path,
    base: &Path,
    output: &Path,
    metadata: &Path,
    image: &str,
    extra_scripts: &[ProvisionScript],
    cpu_count: usize,
    ram_mb: u64,
    replace: bool,
) -> io::Result<()> {
    ensure_private_dir(cache)?;
    let temporary = cache.join(format!(
        ".{image}.provision-{}-{}.raw",
        std::process::id(),
        guest_contract::new_launch_id()?
    ));
    let work = cache.join(format!(".provision-{}-{}", image, std::process::id()));
    if temporary.exists() || work.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "provision temporary path collision",
        ));
    }
    ensure_private_dir(&work)?;
    enum ProvisioningState {
        Complete,
        RecoverAfterCleanup {
            launch_id: String,
            wait_error: io::Error,
        },
    }
    let preparation = (|| {
        copy_disk(base, &temporary)?;
        let current = fs::metadata(&temporary)?.len();
        if current < DISK_BYTES {
            OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temporary)?
                .set_len(DISK_BYTES)?;
        }
        inject_launcher(
            cache,
            &temporary,
            &work.join("maintenance-control"),
            &work.join("maintenance-status"),
            cpu_count,
            ram_mb,
        )?;
        let launch_id = guest_contract::new_launch_id()?;
        atomic_write(
            &work.join("expected-provision-launch-id"),
            format!("{launch_id}\n").as_bytes(),
            PRIVATE_FILE_MODE,
        )?;
        match live_provision(
            cache,
            &temporary,
            &work,
            image,
            base,
            extra_scripts,
            cpu_count,
            ram_mb,
            &launch_id,
        ) {
            Ok(()) => Ok(ProvisioningState::Complete),
            Err(LiveVmError::Io(error)) => Err(error),
            Err(LiveVmError::RecoverAfterDrop(wait_error)) => {
                Ok(ProvisioningState::RecoverAfterCleanup {
                    launch_id,
                    wait_error,
                })
            }
        }
    })();
    let mut final_recovery_launch_id = None;
    let mut result = (|| {
        if let ProvisioningState::RecoverAfterCleanup {
            launch_id,
            wait_error,
        } = preparation?
        {
            final_recovery_launch_id = Some(launch_id.clone());
            let status = work.join("provision-status");
            let terminal =
                recover_terminal_after_cleanup(&status, &launch_id, wait_error, |status| {
                    matches!(&status.state, GuestState::Success | GuestState::Failed)
                })?;
            if terminal.state != GuestState::Success {
                return Err(status_error("provision", &terminal));
            }
            final_recovery_launch_id = None;
        }
        publish_template(cache, &temporary, output, metadata, image, replace)
    })();
    if result.is_err()
        && let Some(launch_id) = &final_recovery_launch_id
    {
        let original = result.expect_err("result was checked as an error");
        result = match recover_terminal_after_cleanup(
            &work.join("provision-status"),
            launch_id,
            original,
            |status| matches!(&status.state, GuestState::Success | GuestState::Failed),
        ) {
            Ok(terminal) if terminal.state == GuestState::Success => {
                publish_template(cache, &temporary, output, metadata, image, replace)
            }
            Ok(terminal) => Err(status_error("provision", &terminal)),
            Err(error) => Err(error),
        };
    }
    if result.is_err() {
        let preserved = preserve_failure_logs(cache, image, &work);
        if let (Some(launch_id), Some(preserved)) = (&final_recovery_launch_id, preserved.as_ref())
            && let Ok(terminal) =
                guest_contract::parse_status(&preserved.join("provision-status"), launch_id)
        {
            if terminal.state == GuestState::Success {
                result = publish_template(cache, &temporary, output, metadata, image, replace);
                if result.is_ok() {
                    let _ = fs::remove_dir_all(preserved);
                }
            } else if terminal.state == GuestState::Failed {
                result = Err(status_error("provision", &terminal));
            }
        }
        if let Err(error) = &result {
            let _ = fs::remove_file(&temporary);
            eprintln!(
                "Provisioning failed; bounded status logs were preserved under {}/provision-failures",
                cache.display()
            );
            eprintln!("Provisioning error: {error}");
        }
    }
    let _ = fs::remove_dir_all(&work);
    result
}

fn publish_template(
    cache: &Path,
    temporary: &Path,
    output: &Path,
    metadata: &Path,
    image: &str,
    replace: bool,
) -> io::Result<()> {
    let temporary_metadata = cache.join(format!(".{image}.meta-{}", std::process::id()));
    project::write_compatible_disk_metadata(&temporary_metadata, None)?;
    if replace {
        // Compatibility was checked before work began. Replacement is explicit,
        // but no old file is touched until the new disk has fully succeeded.
        fs::rename(temporary, output)?;
        fs::rename(&temporary_metadata, metadata)
    } else {
        fs::hard_link(temporary, output)?;
        if let Err(error) = fs::hard_link(&temporary_metadata, metadata) {
            let _ = fs::remove_file(output);
            return Err(error);
        }
        let _ = fs::remove_file(temporary);
        let _ = fs::remove_file(&temporary_metadata);
        Ok(())
    }
}

fn inject_launcher(
    cache: &Path,
    disk: &Path,
    control: &Path,
    status: &Path,
    cpu_count: usize,
    ram_mb: u64,
) -> io::Result<()> {
    let artifacts = MaintenanceBuilder::new(cache.join("maintenance")).ensure()?;
    let launch_id = guest_contract::new_launch_id()?;
    guest_contract::prepare_maintenance_control(control, status, &launch_id)?;
    let mut vm = Some(MaintenanceVm::create(
        &artifacts.kernel,
        &artifacts.initramfs,
        disk,
        control,
        status,
        cpu_count,
        ram_mb,
    )?);
    vm.as_ref().expect("maintenance VM is present").start()?;
    let terminal = wait_guest_status(
        status,
        &launch_id,
        MAINTENANCE_TIMEOUT,
        |status| matches!(&status.state, GuestState::Success | GuestState::Failed),
        || {
            vm.as_ref()
                .expect("maintenance VM is present")
                .has_stopped_or_failed()
        },
    );
    let terminal = match terminal {
        Ok(terminal) => terminal,
        Err(wait_error) => {
            let _ = vm.as_ref().expect("maintenance VM is present").stop();
            drop(vm.take());
            recover_terminal_after_cleanup(status, &launch_id, wait_error, |status| {
                matches!(&status.state, GuestState::Success | GuestState::Failed)
            })?
        }
    };
    if terminal.state != GuestState::Success {
        if let Some(vm) = &vm {
            let _ = vm.stop();
        }
        return Err(status_error("maintenance", &terminal));
    }
    let Some(vm) = vm else {
        return Ok(());
    };
    require_normal_vm_stop(
        vm.wait_for_stop(Duration::from_secs(30)),
        || vm.stop(),
        "maintenance",
    )
}

#[allow(clippy::too_many_arguments)]
fn live_provision(
    cache: &Path,
    disk: &Path,
    work: &Path,
    image: &str,
    base: &Path,
    extra_scripts: &[ProvisionScript],
    cpu_count: usize,
    ram_mb: u64,
    launch_id: &str,
) -> Result<(), LiveVmError> {
    let control = work.join("provision-control");
    let status = work.join("provision-status");
    let mut scripts: Vec<&ProvisionScript> = vec![
        BUILTIN_PROVISION_SCRIPTS
            .iter()
            .find(|script| script.name == "base")
            .expect("base script is bundled"),
    ];
    scripts.extend(extra_scripts);
    let names = scripts
        .iter()
        .map(|script| script.name.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    let metadata = [
        ("VIBER_PROVISION_IMAGE", image),
        (
            "VIBER_PROVISION_BASE",
            base.to_str().unwrap_or("non-UTF8-base"),
        ),
        ("VIBER_GIT_SHA", env!("GIT_SHA")),
        ("VIBER_BUILD_DATE", env!("BUILD_DATE")),
        ("VIBER_PROVISION_SCRIPTS", names.as_str()),
    ];
    let scripts: Vec<_> = scripts
        .into_iter()
        .map(|script| (script.name.to_string(), script.content.to_string()))
        .collect();
    guest_contract::prepare_provision_control(&control, &status, launch_id, &metadata, &scripts)?;
    run_live_provision_vm(
        cache, disk, work, image, cpu_count, ram_mb, &control, &status, launch_id,
    )
}

enum LiveVmError {
    Io(io::Error),
    RecoverAfterDrop(io::Error),
}

impl From<io::Error> for LiveVmError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_live_provision_vm(
    cache: &Path,
    disk: &Path,
    work: &Path,
    image: &str,
    cpu_count: usize,
    ram_mb: u64,
    control: &Path,
    status: &Path,
    launch_id: &str,
) -> Result<(), LiveVmError> {
    let plan = ResolvedLaunchPlan::resolve(
        "00000000000000000000000000000000".into(),
        work.to_path_buf(),
        disk.to_path_buf(),
        &RequestedConstraints {
            image: Some(image.into()),
            cpu_count: Some(cpu_count),
            ram_mb: Some(ram_mb),
            network: Some(NetworkMode::Nat),
            default_mounts: Some(false),
            shares: Some(Vec::new()),
        },
        None,
        Vec::new(),
    );
    let helper = cache.join("viber-usernet");
    let network = NetworkMode::Nat
        .prepare(&helper, Some(work))
        .map_err(|error| io::Error::other(error.to_string()))?;
    let vm = ProjectVm::create(
        &plan,
        control,
        status,
        &work.join("provision-efi-variables"),
        network,
    )?;
    vm.start()?;
    let terminal = wait_guest_status(
        status,
        launch_id,
        PROVISION_TIMEOUT,
        |status| matches!(&status.state, GuestState::Success | GuestState::Failed),
        || vm.has_stopped_or_failed(),
    );
    let terminal = match terminal {
        Ok(terminal) => terminal,
        Err(wait_error) => {
            let _ = vm.stop();
            return Err(LiveVmError::RecoverAfterDrop(wait_error));
        }
    };
    if terminal.state != GuestState::Success {
        let _ = vm.stop();
        return Err(LiveVmError::Io(status_error("provision", &terminal)));
    }
    require_normal_vm_stop(
        vm.wait_for_stop(Duration::from_secs(60)),
        || vm.stop(),
        "provisioning",
    )?;
    Ok(())
}

fn require_normal_vm_stop(
    wait_result: io::Result<()>,
    force_cleanup: impl FnOnce() -> io::Result<()>,
    operation: &str,
) -> io::Result<()> {
    if let Err(wait_error) = wait_result {
        let cleanup = force_cleanup();
        return Err(io::Error::new(
            wait_error.kind(),
            format!(
                "{operation} guest published success but did not stop normally: {wait_error}; force cleanup {}",
                if cleanup.is_ok() {
                    "completed"
                } else {
                    "failed"
                }
            ),
        ));
    }
    Ok(())
}

fn wait_guest_status<F, S>(
    status_dir: &Path,
    launch_id: &str,
    timeout: Duration,
    terminal: F,
    vm_stopped_or_failed: S,
) -> io::Result<guest_contract::GuestStatus>
where
    F: Fn(&guest_contract::GuestStatus) -> bool,
    S: Fn() -> bool,
{
    wait_guest_status_with_timing(
        status_dir,
        launch_id,
        timeout,
        STATUS_POLL_INTERVAL,
        STATUS_STOP_GRACE,
        terminal,
        vm_stopped_or_failed,
    )
}

#[allow(clippy::too_many_arguments)]
fn wait_guest_status_with_timing<F, S>(
    status_dir: &Path,
    launch_id: &str,
    timeout: Duration,
    poll_interval: Duration,
    stopped_grace: Duration,
    terminal: F,
    vm_stopped_or_failed: S,
) -> io::Result<guest_contract::GuestStatus>
where
    F: Fn(&guest_contract::GuestStatus) -> bool,
    S: Fn() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        thread::sleep(poll_interval);
        vm::pump_run_loop();
        if let Some(status) = read_terminal_status(status_dir, launch_id, &terminal)? {
            return Ok(status);
        }
        if vm_stopped_or_failed() {
            let grace_deadline = deadline.min(Instant::now() + stopped_grace);
            loop {
                if let Some(status) = read_terminal_status(status_dir, launch_id, &terminal)? {
                    return Ok(status);
                }
                let now = Instant::now();
                if now >= grace_deadline {
                    break;
                }
                thread::sleep(poll_interval.min(grace_deadline - now));
                vm::pump_run_loop();
            }
            return Err(io::Error::other(
                "guest VM stopped or entered an error state before publishing terminal status",
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for guest status",
            ));
        }
    }
}

fn read_terminal_status<F>(
    status_dir: &Path,
    launch_id: &str,
    terminal: &F,
) -> io::Result<Option<guest_contract::GuestStatus>>
where
    F: Fn(&guest_contract::GuestStatus) -> bool,
{
    match guest_contract::parse_status(&status_dir.join("status"), launch_id) {
        Ok(status) if terminal(&status) => Ok(Some(status)),
        Ok(_) => Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn recover_terminal_after_cleanup<F>(
    status_dir: &Path,
    launch_id: &str,
    wait_error: io::Error,
    terminal: F,
) -> io::Result<guest_contract::GuestStatus>
where
    F: Fn(&guest_contract::GuestStatus) -> bool,
{
    recover_terminal_after_cleanup_with_timing(
        status_dir,
        launch_id,
        wait_error,
        STATUS_CLEANUP_GRACE,
        STATUS_CLEANUP_POLL_INTERVAL,
        terminal,
    )
}

fn recover_terminal_after_cleanup_with_timing<F>(
    status_dir: &Path,
    launch_id: &str,
    wait_error: io::Error,
    grace: Duration,
    poll_interval: Duration,
    terminal: F,
) -> io::Result<guest_contract::GuestStatus>
where
    F: Fn(&guest_contract::GuestStatus) -> bool,
{
    let deadline = Instant::now() + grace;
    loop {
        if let Some(status) = read_terminal_status(status_dir, launch_id, &terminal)? {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(wait_error);
        }
        thread::sleep(poll_interval.min(deadline - now));
    }
}

fn status_error(operation: &str, status: &guest_contract::GuestStatus) -> io::Error {
    io::Error::other(format!(
        "{operation} failed in phase {}{}{}",
        status.phase,
        status
            .exit_code
            .map_or(String::new(), |code| format!(" with exit code {code}")),
        status
            .message
            .as_ref()
            .map_or(String::new(), |message| format!(": {message}"))
    ))
}

fn resolve_scripts(arguments: &[String]) -> io::Result<Vec<ProvisionScript>> {
    arguments
        .iter()
        .map(|argument| {
            if let Some(name) = argument.strip_prefix('@') {
                BUILTIN_PROVISION_SCRIPTS
                    .iter()
                    .find(|script| script.name == name && name != "base")
                    .cloned()
                    .ok_or_else(|| {
                        invalid(&format!(
                            "unknown built-in provisioning script: @{name}\n{}",
                            provisioning_banner()
                        ))
                    })
            } else {
                let bytes = read_bounded_regular(Path::new(argument), 16 * 1024 * 1024)?;
                let content = String::from_utf8(bytes)
                    .map_err(|_| invalid("provisioning script is not UTF-8"))?;
                Ok(ProvisionScript {
                    name: Cow::Owned(
                        Path::new(argument)
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    description: Cow::Borrowed(""),
                    content: Cow::Owned(content),
                })
            }
        })
        .collect()
}

fn resolve_base(cache: &Path, base: Option<&str>) -> io::Result<PathBuf> {
    match base {
        None => ensure_base(cache),
        Some(value) if value.contains('/') => {
            let path = PathBuf::from(value).canonicalize()?;
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.file_type().is_file() {
                return Err(invalid("provision base must be a regular raw disk"));
            }
            Ok(path)
        }
        Some(name) => {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte == b'-' || byte == b'_' || byte.is_ascii_alphanumeric())
            {
                return Err(invalid("invalid base template name"));
            }
            let (raw, metadata) = template_paths(cache, name);
            require_template(&raw, &metadata)?;
            Ok(raw)
        }
    }
}

fn ensure_base(cache: &Path) -> io::Result<PathBuf> {
    let compressed = cache.join(BASE_URL.rsplit('/').next().expect("base URL filename"));
    let raw = cache.join("debian-13-nocloud-arm64.raw");
    if raw.exists() {
        let metadata = fs::symlink_metadata(&raw)?;
        if !metadata.file_type().is_file() {
            return Err(invalid("cached Debian base is not a regular file"));
        }
        return Ok(raw);
    }
    if compressed.exists() {
        verify_base_download(&compressed)?;
    } else {
        let temporary = cache.join(format!(".base-download-{}", std::process::id()));
        let _ = fs::remove_file(&temporary);
        let status = Command::new("/usr/bin/curl")
            .args([
                "--fail",
                "--location",
                "--proto",
                "=https",
                "--tlsv1.2",
                "--output",
            ])
            .arg(&temporary)
            .arg(BASE_URL)
            .status()?;
        if !status.success() {
            let _ = fs::remove_file(&temporary);
            return Err(io::Error::other("Debian base download failed"));
        }
        verify_base_download(&temporary)?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
        fs::rename(&temporary, &compressed)?;
    }
    let temporary = cache.join(format!(".base-raw-{}", std::process::id()));
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .open(&temporary)?;
    let status = Command::new("/usr/bin/tar")
        .args(["-xOf"])
        .arg(&compressed)
        .arg("disk.raw")
        .stdout(Stdio::from(output))
        .status()?;
    if !status.success() {
        let _ = fs::remove_file(&temporary);
        return Err(io::Error::other("Debian base extraction failed"));
    }
    fs::rename(&temporary, &raw)?;
    Ok(raw)
}

fn verify_base_download(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() != BASE_COMPRESSED_SIZE {
        return Err(invalid(
            "cached Debian base download has an unexpected type or size; remove it explicitly to retry",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut child = Command::new("/usr/bin/shasum")
        .args(["-a", "512"])
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .expect("captured output")
        .take(1025)
        .read_to_end(&mut output)?;
    if !child.wait()?.success() || output.len() > 1024 {
        return Err(invalid("could not verify Debian base download"));
    }
    let digest = std::str::from_utf8(&output)
        .ok()
        .and_then(|text| text.split_ascii_whitespace().next())
        .unwrap_or("");
    if digest != BASE_SHA512 {
        return Err(invalid(
            "cached Debian base download failed its pinned SHA-512; remove it explicitly to retry",
        ));
    }
    Ok(())
}

fn template_paths(cache: &Path, image: &str) -> (PathBuf, PathBuf) {
    (
        cache.join(format!("{image}.raw")),
        cache.join(format!("{image}.meta")),
    )
}

fn require_template(raw: &Path, metadata: &Path) -> io::Result<()> {
    let raw_metadata = fs::symlink_metadata(raw).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("template does not exist: {}", raw.display()),
            )
        } else {
            error
        }
    })?;
    if !raw_metadata.file_type().is_file() {
        return Err(invalid("template disk is not a regular file"));
    }
    project::require_compatible_disk_for(metadata, "template").map_err(|_| invalid(&format!("incompatible cached template at {}; Viber did not modify it. Move both the raw disk and metadata aside, then reprovision explicitly", raw.display())))
}

fn copy_disk_atomic(source: &Path, destination: &Path) -> io::Result<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("disk path has no parent"))?;
    ensure_private_dir(parent)?;
    let temporary = parent.join(format!(".instance-{}.raw", std::process::id()));
    if temporary.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "disk temporary path exists",
        ));
    }
    copy_disk(source, &temporary)?;
    let result = fs::hard_link(&temporary, destination);
    let _ = fs::remove_file(&temporary);
    result
}

fn copy_disk(source: &Path, destination: &Path) -> io::Result<()> {
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    if !source.metadata()?.file_type().is_file() {
        return Err(invalid("disk source is not regular"));
    }
    let mut destination = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .open(destination)?;
    io::copy(&mut source, &mut destination)?;
    destination.sync_all()
}

fn preserve_failure_logs(cache: &Path, image: &str, work: &Path) -> Option<PathBuf> {
    let root = cache
        .join("provision-failures")
        .join(format!("{image}-{}", std::process::id()));
    if ensure_private_dir(&root).is_err() {
        return None;
    }
    for (name, source) in [
        ("maintenance-status", work.join("maintenance-status/status")),
        (
            "maintenance-setup-log",
            work.join("maintenance-status/setup.log"),
        ),
        (
            "expected-provision-launch-id",
            work.join("expected-provision-launch-id"),
        ),
        ("provision-status", work.join("provision-status/status")),
        ("provision-progress", work.join("provision-status/progress")),
        (
            "provision-status-tmp",
            work.join("provision-status/status.tmp"),
        ),
        ("setup-log", work.join("provision-status/setup.log")),
        ("viber-usernet-log", work.join("viber-usernet.log")),
    ] {
        if let Ok(bytes) = read_bounded_regular(&source, guest_contract::MAX_LOG_BYTES) {
            let _ = atomic_write(&root.join(name), &bytes, PRIVATE_FILE_MODE);
        }
    }
    preserve_latest_status_temporary(&root, &work.join("provision-status"));
    Some(root)
}

fn preserve_latest_status_temporary(destination: &Path, status_dir: &Path) {
    let Ok(entries) = fs::read_dir(status_dir) else {
        return;
    };
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for (index, result) in entries.enumerate() {
        if index >= 256 {
            return;
        }
        let Ok(entry) = result else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("status.") || !name.ends_with(".tmp") {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if newest
            .as_ref()
            .is_none_or(|(current, _)| modified >= *current)
        {
            newest = Some((modified, path));
        }
    }
    let Some((_, path)) = newest else {
        return;
    };
    if let Ok(bytes) = read_bounded_regular(&path, guest_contract::MAX_LOG_BYTES) {
        let _ = atomic_write(
            &destination.join("provision-status-tmp"),
            &bytes,
            PRIVATE_FILE_MODE,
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
    fn terminal_status_is_recovered_after_vm_cleanup() {
        struct PublishOnDrop(PathBuf);
        impl Drop for PublishOnDrop {
            fn drop(&mut self) {
                fs::write(
                    &self.0,
                    b"version=1\nlaunch_id=0123456789abcdef0123456789abcdef\nstate=success\nphase=provision\n",
                )
                .unwrap();
            }
        }

        let root =
            std::env::temp_dir().join(format!("viber-post-cleanup-status-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let vm_resources = PublishOnDrop(root.join("pending-status"));
        let published = root.join("pending-status");
        let status_path = root.join("status");
        let visibility = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            fs::rename(published, status_path).unwrap();
        });
        let wait_error = io::Error::other(
            "guest VM stopped or entered an error state before publishing terminal status",
        );

        drop(vm_resources);
        fs::write(root.join("status"), b"malformed snapshot\n").unwrap();
        let status = recover_terminal_after_cleanup_with_timing(
            &root,
            "0123456789abcdef0123456789abcdef",
            wait_error,
            Duration::from_millis(100),
            Duration::from_millis(5),
            |status| matches!(&status.state, GuestState::Success | GuestState::Failed),
        )
        .unwrap();

        visibility.join().unwrap();
        assert_eq!(status.state, GuestState::Success);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stopped_guest_gets_a_bounded_final_status_grace_period() {
        let root =
            std::env::temp_dir().join(format!("viber-stopped-status-grace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let launch_id = "0123456789abcdef0123456789abcdef";
        let status_path = root.join("status");
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            fs::write(
                status_path,
                b"version=1\nlaunch_id=0123456789abcdef0123456789abcdef\nstate=success\nphase=provision\n",
            )
            .unwrap();
        });

        let status = wait_guest_status_with_timing(
            &root,
            launch_id,
            Duration::from_secs(1),
            Duration::from_millis(1),
            Duration::from_millis(100),
            |status| matches!(&status.state, GuestState::Success | GuestState::Failed),
            || true,
        )
        .unwrap();

        writer.join().unwrap();
        assert_eq!(status.state, GuestState::Success);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn template_builder_recovers_status_after_live_provision_returns() {
        let source = include_str!("provision.rs");
        assert!(!source.contains("PROVISION_START_TIMEOUT"));
        let build = source
            .split("fn build_template(")
            .nth(1)
            .unwrap()
            .split("fn inject_launcher(")
            .next()
            .unwrap();
        let live_call = build.find("match live_provision(").unwrap();
        let cleanup_boundary = build.find("})();\n    let result = (||").unwrap();
        let recovery = build.find("recover_terminal_after_cleanup(").unwrap();
        let final_recovery = build.rfind("recover_terminal_after_cleanup(").unwrap();
        let preservation = build.find("preserve_failure_logs(").unwrap();
        let preserved_parse = build.rfind("guest_contract::parse_status(").unwrap();
        assert!(live_call < cleanup_boundary);
        assert!(cleanup_boundary < recovery);
        assert!(recovery < final_recovery);
        assert!(final_recovery < preservation);
        assert!(preservation < preserved_parse);
        assert!(build.contains("LiveVmError::RecoverAfterDrop(wait_error)"));

        let live = source
            .split("fn live_provision(")
            .nth(1)
            .unwrap()
            .split("enum LiveVmError")
            .next()
            .unwrap();
        assert!(live.contains("run_live_provision_vm("));
        assert!(!live.contains("recover_terminal_after_cleanup("));

        let vm_scope = source
            .split("fn run_live_provision_vm(")
            .nth(1)
            .unwrap()
            .split("fn require_normal_vm_stop(")
            .next()
            .unwrap();
        assert_eq!(vm_scope.matches("wait_guest_status(").count(), 1);
        let stop = vm_scope.find("let _ = vm.stop()").unwrap();
        let return_to_outer = vm_scope
            .find("return Err(LiveVmError::RecoverAfterDrop(wait_error))")
            .unwrap();
        assert!(stop < return_to_outer);
    }

    #[test]
    fn maintenance_setup_log_is_preserved_with_failure_status() {
        let root = std::env::temp_dir().join(format!(
            "viber-preserve-maintenance-failure-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let cache = root.join("cache");
        let work = root.join("work");
        fs::create_dir_all(work.join("maintenance-status")).unwrap();
        fs::create_dir_all(work.join("provision-status")).unwrap();
        fs::write(
            work.join("expected-provision-launch-id"),
            b"0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        fs::write(work.join("maintenance-status/status"), b"state=failed\n").unwrap();
        fs::write(
            work.join("maintenance-status/setup.log"),
            b"maintenance setup failed in inspect-target with exit code 1\n",
        )
        .unwrap();
        fs::write(
            work.join("provision-status/status.provision.123.2.tmp"),
            b"partial\n",
        )
        .unwrap();
        fs::write(work.join("viber-usernet.log"), b"network diagnostic\n").unwrap();

        let _ = preserve_failure_logs(&cache, "diagnostic", &work);

        let failure = cache
            .join("provision-failures")
            .join(format!("diagnostic-{}", std::process::id()));
        assert_eq!(
            fs::read(failure.join("expected-provision-launch-id")).unwrap(),
            b"0123456789abcdef0123456789abcdef\n"
        );
        assert_eq!(
            fs::read(failure.join("maintenance-status")).unwrap(),
            b"state=failed\n"
        );
        assert_eq!(
            fs::read(failure.join("maintenance-setup-log")).unwrap(),
            b"maintenance setup failed in inspect-target with exit code 1\n"
        );
        assert_eq!(
            fs::read(failure.join("provision-status-tmp")).unwrap(),
            b"partial\n"
        );
        assert_eq!(
            fs::read(failure.join("viber-usernet-log")).unwrap(),
            b"network diagnostic\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn successful_guest_status_still_requires_a_normal_stop() {
        let cleanup_called = std::cell::Cell::new(false);
        let error = require_normal_vm_stop(
            Err(io::Error::new(io::ErrorKind::TimedOut, "still running")),
            || {
                cleanup_called.set(true);
                Ok(())
            },
            "provisioning",
        )
        .unwrap_err();
        assert!(cleanup_called.get());
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("did not stop normally"));

        let cleanup_called = std::cell::Cell::new(false);
        require_normal_vm_stop(
            Ok(()),
            || {
                cleanup_called.set(true);
                Ok(())
            },
            "maintenance",
        )
        .unwrap();
        assert!(!cleanup_called.get());
    }
}
