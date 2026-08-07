#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod app {
    use std::{
        fs,
        fs::OpenOptions,
        io::{self, Write},
        os::unix::{fs::OpenOptionsExt, process::CommandExt},
        path::{Path, PathBuf},
        process::Command,
    };

    use viber::{
        cli::{self, Command as CliCommand},
        launch_plan::{RequestedConstraints, ResolvedLaunchPlan, SharePlan, render_pending},
        project::{HostStore, Project},
        provision, ssh, supervisor,
    };

    pub fn run_main() {
        if let Err(error) = run() {
            eprintln!("viber: {error}");
            std::process::exit(1);
        }
    }

    fn run() -> io::Result<()> {
        match cli::parse_from(std::env::args_os())? {
            CliCommand::Help => {
                print!("{}\n{}\n", cli::help(), provision::provisioning_banner());
                Ok(())
            }
            CliCommand::Version => {
                println!(
                    "Viber\nhttps://github.com/lynaghk/viber/\nGit SHA: {}\nBuilt: {}",
                    env!("GIT_SHA"),
                    env!("BUILD_DATE")
                );
                Ok(())
            }
            CliCommand::Provision(options) => {
                ensure_signed()?;
                println!(
                    "Provisioned compatible template: {}",
                    provision::provision(&options)?.display()
                );
                Ok(())
            }
            CliCommand::Supervise { project_root, plan } => {
                ensure_signed()?;
                supervisor::run(&project_root, &plan)
            }
            CliCommand::Start(requested) => start(requested, false),
            CliCommand::Restart(requested) => start(requested, true),
            CliCommand::Plan(requested) => print_plan(requested),
            CliCommand::Status => with_project(false, |project| {
                let state = match supervisor::socket_status(project) {
                    Ok(state) => state,
                    Err(_) => supervisor::stale_fallback_state(&supervisor::read_state(project)?),
                };
                print!("{state}");
                Ok(())
            }),
            CliCommand::Logs => with_project(false, |project| {
                print!("{}", supervisor::read_logs(project)?);
                Ok(())
            }),
            CliCommand::Stop => with_project(false, supervisor::stop_and_wait),
            CliCommand::Repair => {
                ensure_signed()?;
                with_project(false, provision::repair)
            }
            CliCommand::Rekey => {
                let root = std::env::current_dir()?;
                let store = HostStore::discover()?;
                if let Ok(old) = store.authoritative_claim(&root) {
                    let socket_available = supervisor::socket_status(&old).is_ok();
                    let lock_available = viber::project::ProjectLock::try_acquire(&old.paths.lock)?;
                    if socket_available || lock_available.is_none() {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "stop the authoritative Project VM before rekeying; its supervisor socket or lock is still owned",
                        ));
                    }
                }
                let project = store.rekey(&root)?;
                println!("Assigned new Project ID: {}", project.id.as_str());
                Ok(())
            }
        }
    }

    fn start(mut requested: RequestedConstraints, restart: bool) -> io::Result<()> {
        ensure_signed()?;
        let store = HostStore::discover()?;
        let root = std::env::current_dir()?;
        let project = store.resolve(&root, true)?;
        enrich_requested_shares(&project, &mut requested)?;

        // This host-only lock coordinates callers, not VM ownership. Keep it while
        // rechecking and spawning so exactly one caller can become the launcher.
        let _launch_coordination =
            viber::project::ProjectLock::acquire(&project.paths.launch_lock)?;

        if let Ok(mut state) = supervisor::socket_status(&project) {
            if !crate_lock_is_held(&project)? {
                // A responsive socket without the authoritative supervisor lock is
                // stale or foreign and must never be treated as a live VM.
                let _ = fs::remove_file(&project.paths.socket);
            } else if restart {
                let active = ResolvedLaunchPlan::read(&project.paths.active_plan)?;
                if let Some(image) = &requested.image
                    && image != &active.image
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--image cannot replace an existing Project disk; preserve/remove the disk explicitly before selecting another template",
                    ));
                }
                supervisor::stop_and_wait(&project)?;
            } else {
                if state.lines().any(|line| line == "state=starting") {
                    state = supervisor::wait_for_ready(&project, &state)?;
                }
                let active = ResolvedLaunchPlan::read(&project.paths.active_plan)?;
                reject_constraint_differences(&active, &requested)?;
                supervisor::revalidate_ready(&project, &state)?;
                let target = supervisor::target_from_state(&project, &state)?;
                println!("{}", ssh::render_target_summary(&target));
                return Ok(());
            }
        }

        // A failed connect may be a stale socket. Only proceed if no supervisor owns
        // the Project lock; the detached child acquires and retains the real lock.
        if crate_lock_is_held(&project)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Project supervisor owns the disk but its control socket is unavailable; inspect `viber logs` and retry",
            ));
        }
        let _ = fs::remove_file(&project.paths.socket);
        let mut inherited = ResolvedLaunchPlan::read(&project.paths.active_plan).ok();
        if let Some(plan) = &mut inherited {
            relocate_inherited(plan, &project);
        }
        if project.paths.disk.exists()
            && let (Some(active), Some(image)) = (&inherited, &requested.image)
            && &active.image != image
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--image cannot replace an existing Project disk; preserve/remove the disk explicitly before selecting another template",
            ));
        }
        let default_shares = if inherited.is_none() {
            default_shares(&project, requested.default_mounts != Some(false))?
        } else {
            Vec::new()
        };
        let plan = ResolvedLaunchPlan::resolve(
            project.id.as_str().to_owned(),
            project.root.clone(),
            project.paths.disk.clone(),
            &requested,
            inherited.as_ref(),
            default_shares,
        );
        provision::ensure_project_disk(&project, &plan.image)?;
        let launch_id = viber::guest_contract::new_launch_id()?;
        let pending = project.paths.pending_dir.join(format!("{launch_id}.plan"));
        plan.write(&pending)?;
        let state = supervisor::spawn_and_wait(&project, &pending);
        let _ = fs::remove_file(&pending);
        let state = state?;
        let active = ResolvedLaunchPlan::read(&project.paths.active_plan)?;
        reject_constraint_differences(&active, &requested)?;
        supervisor::revalidate_ready(&project, &state)?;
        let target = supervisor::target_from_state(&project, &state)?;
        println!("{}", ssh::render_target_summary(&target));
        Ok(())
    }

    fn reject_constraint_differences(
        active: &ResolvedLaunchPlan,
        requested: &RequestedConstraints,
    ) -> io::Result<()> {
        let differences = active.diff_constraints(requested);
        if differences.is_empty() {
            return Ok(());
        }
        let rendered = differences
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n  ");
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "Project VM is already running with an immutable Active Configuration:\n  {rendered}\nUse `viber restart` with the requested options."
            ),
        ))
    }

    fn print_plan(mut requested: RequestedConstraints) -> io::Result<()> {
        let store = HostStore::locate()?;
        let current = std::env::current_dir()?;
        let project = match store.resolve_readonly(&current) {
            Ok(project) => project,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let root = current.canonicalize()?;
                viber::project::detect_incompatible_project_disk(&root)?;
                enrich_requested_shares_for_root_readonly(&root, &mut requested)?;
                let defaults = if requested.shares.is_none() {
                    default_shares_for_root_readonly(
                        &root,
                        requested.default_mounts != Some(false),
                    )?
                } else {
                    Vec::new()
                };
                print!("{}", render_pending(root, &requested, defaults)?);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        enrich_requested_shares_readonly(&project, &mut requested)?;
        let mut inherited = ResolvedLaunchPlan::read(&project.paths.active_plan).ok();
        if let Some(plan) = &mut inherited {
            relocate_inherited(plan, &project);
        }
        let defaults = if inherited.is_none() {
            default_shares_readonly(&project, requested.default_mounts != Some(false))?
        } else {
            Vec::new()
        };
        let plan = ResolvedLaunchPlan::resolve(
            project.id.as_str().to_owned(),
            project.root.clone(),
            project.paths.disk.clone(),
            &requested,
            inherited.as_ref(),
            defaults,
        );
        print!("{}", plan.render());
        Ok(())
    }

    fn relocate_inherited(plan: &mut ResolvedLaunchPlan, project: &Project) {
        if plan.project_root == project.root {
            plan.disk = project.paths.disk.clone();
            return;
        }
        let old_root = plan.project_root.clone();
        let old_guest = old_root
            .file_name()
            .map(|name| Path::new("/root").join(name));
        let new_guest = project
            .root
            .file_name()
            .map(|name| Path::new("/root").join(name));
        for share in &mut plan.shares {
            if let Ok(relative) = share.host.strip_prefix(&old_root) {
                share.host = project.root.join(relative);
            }
            if old_guest.as_ref() == Some(&share.guest)
                && let Some(new_guest) = &new_guest
            {
                share.guest = new_guest.clone();
            }
        }
        plan.project_root = project.root.clone();
        plan.disk = project.paths.disk.clone();
    }

    fn enrich_requested_shares(
        project: &Project,
        requested: &mut RequestedConstraints,
    ) -> io::Result<()> {
        if requested.default_mounts == Some(false) {
            if requested.shares.is_none() {
                requested.shares = Some(Vec::new());
            }
        } else if let Some(custom) = requested.shares.take() {
            let mut shares = default_shares(project, true)?;
            shares.extend(custom);
            requested.shares = Some(shares);
        }
        Ok(())
    }

    fn enrich_requested_shares_readonly(
        project: &Project,
        requested: &mut RequestedConstraints,
    ) -> io::Result<()> {
        enrich_requested_shares_for_root_readonly(&project.root, requested)
    }

    fn enrich_requested_shares_for_root_readonly(
        root: &Path,
        requested: &mut RequestedConstraints,
    ) -> io::Result<()> {
        if requested.default_mounts == Some(false) {
            if requested.shares.is_none() {
                requested.shares = Some(Vec::new());
            }
        } else if let Some(custom) = requested.shares.take() {
            let mut shares = default_shares_for_root_readonly(root, true)?;
            shares.extend(custom);
            requested.shares = Some(shares);
        }
        Ok(())
    }

    fn default_shares(project: &Project, enabled: bool) -> io::Result<Vec<SharePlan>> {
        if !enabled {
            return Ok(Vec::new());
        }
        let cache = HostStore::cache_dir()?;
        let mise = cache.join(".guest-mise-cache");
        viber::atomic_file::ensure_private_dir(&mise)?;
        default_shares_with_mise(project, Some(mise))
    }

    fn default_shares_readonly(project: &Project, enabled: bool) -> io::Result<Vec<SharePlan>> {
        default_shares_for_root_readonly(&project.root, enabled)
    }

    fn default_shares_for_root_readonly(root: &Path, enabled: bool) -> io::Result<Vec<SharePlan>> {
        if !enabled {
            return Ok(Vec::new());
        }
        let cache = match std::env::var_os("XDG_CACHE_HOME") {
            Some(value) => PathBuf::from(value).join("viber"),
            None => PathBuf::from(
                std::env::var_os("HOME")
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is unset"))?,
            )
            .join(".cache/viber"),
        };
        let mise = cache.join(".guest-mise-cache");
        default_shares_for_root_with_mise(root, mise.is_dir().then_some(mise))
    }

    fn default_shares_with_mise(
        project: &Project,
        mise: Option<PathBuf>,
    ) -> io::Result<Vec<SharePlan>> {
        default_shares_for_root_with_mise(&project.root, mise)
    }

    fn default_shares_for_root_with_mise(
        root: &Path,
        mise: Option<PathBuf>,
    ) -> io::Result<Vec<SharePlan>> {
        let project_name = root.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Project root has no name")
        })?;
        let mut shares = vec![SharePlan {
            host: root.to_path_buf(),
            guest: Path::new("/root").join(project_name),
            read_only: false,
        }];
        if let Some(host) = mise {
            shares.push(SharePlan {
                host,
                guest: "/root/.local/share/mise".into(),
                read_only: false,
            });
        }
        let home = PathBuf::from(
            std::env::var_os("HOME")
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is unset"))?,
        );
        for (host, guest) in [
            (home.join(".m2"), "/root/.m2"),
            (home.join(".cargo/registry"), "/root/.cargo/registry"),
            (home.join(".codex"), "/root/.codex"),
            (home.join(".claude"), "/root/.claude"),
            (home.join(".gemini"), "/root/.gemini"),
            (home.join(".pi"), "/root/.pi"),
        ] {
            if host.is_dir() {
                shares.push(SharePlan {
                    host,
                    guest: guest.into(),
                    read_only: false,
                });
            }
        }
        Ok(shares)
    }

    fn with_project<T>(
        create: bool,
        operation: impl FnOnce(&Project) -> io::Result<T>,
    ) -> io::Result<T> {
        let store = HostStore::discover()?;
        let project = store.resolve(&std::env::current_dir()?, create)?;
        operation(&project)
    }

    fn crate_lock_is_held(project: &Project) -> io::Result<bool> {
        match viber::project::ProjectLock::try_acquire(&project.paths.lock)? {
            Some(lock) => {
                drop(lock);
                Ok(false)
            }
            None => Ok(true),
        }
    }

    fn ensure_signed() -> io::Result<()> {
        let executable = std::env::current_exe()?;
        let output = Command::new("/usr/bin/codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(&executable)
            .output();
        if output.as_ref().is_ok_and(|value| {
            value.status.success()
                && String::from_utf8_lossy(&value.stdout)
                    .contains("com.apple.security.virtualization")
        }) {
            return Ok(());
        }
        let temporary =
            std::env::temp_dir().join(format!("viber-entitlements-{}.plist", std::process::id()));
        let mut entitlements = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary)?;
        entitlements.write_all(include_bytes!("entitlements.plist"))?;
        entitlements.sync_all()?;
        drop(entitlements);
        let status = Command::new("/usr/bin/codesign")
            .args(["--sign", "-", "--force", "--entitlements"])
            .arg(&temporary)
            .arg(&executable)
            .status();
        let _ = fs::remove_file(&temporary);
        if !status?.success() {
            return Err(io::Error::other("codesign failed"));
        }
        let error = Command::new(executable)
            .args(std::env::args_os().skip(1))
            .exec();
        Err(io::Error::other(format!(
            "failed to re-exec signed binary: {error}"
        )))
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    app::run_main();
}

#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
fn main() {
    eprintln!("viber does not support Intel macOS; use an ARM Mac running supported macOS");
    std::process::exit(1);
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("viber requires an ARM Mac running supported macOS");
    std::process::exit(1);
}
