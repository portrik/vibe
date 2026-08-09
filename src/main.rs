use std::{
    env, fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

mod cli;
mod configuration;
mod file_share;
mod image;
mod networking;
mod provisioning;
mod shell;

use crate::{
    cli::CliArgs,
    configuration::{DEBIAN_COMPRESSED_DISK_URL, DEFAULT_IMAGE_NAME},
    networking::PreparedNetworkBackend,
    provisioning::run_vm,
};
use cli::{CliCommand, parse_cli};
use configuration::{INSTANCE_DIR_NAME, INSTANCE_DISK_IMAGE_NAME};
use file_share::DirectoryShare;
use image::{ensure_base_image, ensure_default_image, image_path};
use provisioning::{
    LoginAction, env_login_actions, motd_login_action, provision_image, provisioning_scripts_banner,
};

include!(concat!(env!("OUT_DIR"), "/provisioning.rs"));

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_cli()?;

    if args.version {
        print_version();

        std::process::exit(0);
    }

    if args.help {
        print_help();

        std::process::exit(0);
    }

    let home = env::var("HOME").map(PathBuf::from)?;
    let cache_home = env::var("XDG_CACHE_HOME").map_or_else(|_| home.join(".cache"), PathBuf::from);
    let cache_dir = cache_home.join("vibe");
    let guest_mise_cache = cache_dir.join(".guest-mise-cache");
    let basename_compressed = DEBIAN_COMPRESSED_DISK_URL.rsplit('/').next().unwrap();
    let base_compressed = cache_dir.join(basename_compressed);
    let base_raw = cache_dir.join(format!(
        "{}.raw",
        basename_compressed.trim_end_matches(".tar.xz")
    ));

    // Prepare system-wide directories
    fs::create_dir_all(&cache_dir)?;
    fs::create_dir_all(&guest_mise_cache)?;

    ensure_signed();

    let usernet_helper_path = cache_dir.join("vibe-usernet");
    let prepare_network_backend = |log_dir: Option<&Path>| {
        args.clone()
            .network_mode
            .prepare(&usernet_helper_path, log_dir)
            .unwrap()
    };

    let mise_directory_share =
        DirectoryShare::new(guest_mise_cache, "/root/.local/share/mise".into(), false)?;

    let context = CommandContext {
        base_raw,
        base_compressed,
        cache_dir,
        mise_directory_share,
        args: args.clone(),
        home,
    };

    match args.command.clone() {
        CliCommand::Provision {
            base,
            image,
            replace,
            scripts,
            cpu_count,
            ram_bytes,
        } => handle_provision_command(
            base,
            image,
            replace,
            scripts,
            cpu_count,
            ram_bytes,
            context,
            prepare_network_backend,
        ),
        CliCommand::Run { disk, image } => {
            handle_run_command(disk, image, context, prepare_network_backend)
        }
    }
}

struct CommandContext {
    cache_dir: PathBuf,
    base_raw: PathBuf,
    base_compressed: PathBuf,
    mise_directory_share: DirectoryShare,
    args: CliArgs,
    home: PathBuf,
}

fn ensure_instance_disk(
    instance_raw: &Path,
    template_raw: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if instance_raw.exists() {
        return Ok(());
    }

    println!("Creating instance disk from {}...", template_raw.display());
    std::fs::create_dir_all(instance_raw.parent().unwrap())?;
    fs::copy(template_raw, instance_raw)?;
    Ok(())
}

// Ensure the running binary has com.apple.security.virtualization entitlements by checking and, if not, signing and relaunching.
pub fn ensure_signed() {
    let exe = std::env::current_exe().expect("failed to get current exe path");
    let exe_str = exe.to_str().expect("exe path not valid utf-8");

    let has_required_entitlements = {
        let output = Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml", exe.to_str().unwrap()])
            .output();

        match output {
            Ok(o) if o.status.success() => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                stdout.contains("com.apple.security.virtualization")
            }
            _ => false,
        }
    };

    if has_required_entitlements {
        return;
    }

    const ENTITLEMENTS: &str = include_str!("entitlements.plist");
    let entitlements_path = std::env::temp_dir().join("entitlements.plist");
    std::fs::write(&entitlements_path, ENTITLEMENTS).expect("failed to write entitlements");

    let status = Command::new("codesign")
        .args([
            "--sign",
            "-",
            "--force",
            "--entitlements",
            entitlements_path.to_str().unwrap(),
            exe_str,
        ])
        .status();

    let _ = std::fs::remove_file(&entitlements_path);

    match status {
        Ok(s) if s.success() => {
            let err = Command::new(&exe).args(std::env::args_os().skip(1)).exec();
            eprintln!("failed to re-exec after signing: {err}");
            std::process::exit(1);
        }
        Ok(s) => {
            eprintln!("codesign failed with status: {s}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("failed to run codesign: {e}");
            std::process::exit(1);
        }
    }
}

fn print_version() {
    println!("Vibe");
    println!("https://github.com/lynaghk/vibe/");
    println!("Git SHA: {}", env!("GIT_SHA"));
    println!("Built: {}", env!("BUILD_DATE"));
}

fn print_help() {
    println!("Vibe is a quick way to spin up a Linux virtual machine on Mac to sandbox LLM agents.

vibe [OPTIONS] [LOGIN-ACTIONS ...] [path/to/disk.raw]
vibe provision [PROVISIONING_OPTIONS] [@built-in | path/to/script.sh ...]

Options:

--help                                                    Print this help message.
--version                                                 Print the version (commit SHA and build date).
--image NAME                                              Use this template image (ignored if `{INSTANCE_DIR_NAME}/{INSTANCE_DISK_IMAGE_NAME}` already exists)
--no-default-mounts                                       Disable all default mounts, including .git and .vibe project subfolder masking.
--env NAME                                                Export host environment variable NAME inside VM.
                                                        Errors if NAME is unset or empty.
--mount HOST_PATH:GUEST_PATH[:read-only | :read-write]    Mount HOST_PATH inside VM at GUEST_PATH (default mode `:read-write`)
                                                        Errors if HOST_PATH does not exist.
--network <nat|vznat>                                     Guest networking mode (default `nat`).
                                                        `nat` uses Vibe's bundled user-mode network stack.
                                                        `vznat` uses Apple's VZNATNetworkDeviceAttachment.
--cpus COUNT                                              Number of virtual CPUs (default 2).
--ram MEGABYTES                                           RAM size in megabytes (default 2048).

Login actions (executed in order after root login, repeatable):

--script PATH_TO_SCRIPT                                   Run script in VM; stop if it exits non-zero.
--send SOME_COMMAND                                       Type SOME_COMMAND followed by newline into the VM.
--expect STRING [timeout-seconds]                         Wait for STRING to appear in console output before executing next login action.
                                                        If STRING does not appear within timeout (default 30 seconds), shutdown VM with error.

Provisioning creates a new named image by running (built-in) scripts. Options:

--base NAME_OR_PATH                                       Use this existing image or path/to/image.raw as base for new image (default Debian Stable).
--image NAME                                              Name for new image (default `default`).
--replace                                                 Replace existing image with NAME, if one exists.
--cpus COUNT                                              Number of virtual CPUs for the provisioning VM (default 2).
--ram MEGABYTES                                           RAM size in megabytes for the provisioning VM (default 2048).

{}",
             provisioning_scripts_banner()
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_provision_command(
    base: Option<String>,
    image: String,
    replace: bool,
    scripts: Vec<ProvisionScript>,
    cpu_count: usize,
    ram_bytes: u64,
    context: CommandContext,
    prepare_network_backend: impl Fn(Option<&Path>) -> PreparedNetworkBackend,
) -> Result<(), Box<dyn std::error::Error + 'static>> {
    let base_raw = match base {
        Some(base) if base.contains('/') => PathBuf::from(base),
        Some(base) => image_path(&context.cache_dir, &base),
        None => {
            ensure_base_image(&context.base_raw, &context.base_compressed)?;
            context.base_raw
        }
    };

    if !base_raw.exists() {
        return Err(format!("Base image does not exist: {}", base_raw.display()).into());
    }

    provision_image(
        &base_raw,
        &image_path(&context.cache_dir, &image),
        replace,
        &scripts,
        std::slice::from_ref(&context.mise_directory_share),
        prepare_network_backend,
        cpu_count,
        ram_bytes,
    )
}

fn handle_run_command(
    disk: Option<PathBuf>,
    image: String,
    context: CommandContext,
    prepare_network_backend: impl Fn(Option<&Path>) -> PreparedNetworkBackend,
) -> Result<(), Box<dyn std::error::Error + 'static>> {
    let project_root = env::current_dir()?;
    let project_name = project_root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let instance_dir = project_root.join(INSTANCE_DIR_NAME);
    let instance_raw = instance_dir.join(INSTANCE_DISK_IMAGE_NAME);
    // Only persist the networking log for the managed instance disk in `.vibe/`.
    // For external `--disk` there's no natural per-instance directory to write to, so skip logging.
    let log_to_instance = disk.is_none();
    let disk_path = if let Some(path) = disk {
        if !path.exists() {
            return Err(format!("Disk image does not exist: {}", path.display()).into());
        }
        path.clone()
    } else {
        if image != DEFAULT_IMAGE_NAME && instance_raw.exists() {
            eprintln!("Ignoring --image {image}, using {}", instance_raw.display());
        }
        let template_raw = image_path(&context.cache_dir, &image);
        if image == DEFAULT_IMAGE_NAME {
            ensure_default_image(
                &context.base_raw,
                &context.base_compressed,
                &template_raw,
                std::slice::from_ref(&context.mise_directory_share),
                &prepare_network_backend,
            )?;
        } else if !template_raw.exists() {
            return Err(
                format!("Template image does not exist: {}", template_raw.display()).into(),
            );
        }
        ensure_instance_disk(&instance_raw, &template_raw)?;

        instance_raw
    };

    let mut login_actions = Vec::new();
    let mut directory_shares = Vec::new();

    if !context.args.no_default_mounts {
        login_actions.push(LoginAction::Send(format!(" cd {project_name}")));

        // Discourage read/write of project dir subfolders within the VM.
        // Note that this isn't secure, since the VM runs as root and could unmount this.
        // I couldn't find an alternative way to do this --- the MacOS sandbox doesn't apply to the Apple Virtualization system =(
        for subfolder in [".git", INSTANCE_DIR_NAME] {
            if project_root.join(subfolder).exists() {
                login_actions.push(LoginAction::Send(format!(
                    r" mount -t tmpfs tmpfs {subfolder}"
                )));
            }
        }

        directory_shares.push(
            DirectoryShare::new(
                project_root,
                PathBuf::from("/root/").join(project_name),
                false,
            )
            .expect("Project directory must exist"),
        );

        directory_shares.push(context.mise_directory_share);
        // Activate mise if applicable.
        // This is in addition to the .bashrc, since mise activation must occur after the shared tool cache is mounted.
        login_actions.push(LoginAction::Send(
            " if [ -x \"$HOME/.local/bin/mise\" ]; then eval \"$(\"$HOME/.local/bin/mise\" activate bash)\"; fi"
                .to_string(),
        ));

        // Add default shares, if they exist
        for share in [
            DirectoryShare::new(context.home.join(".m2"), "/root/.m2".into(), false),
            DirectoryShare::new(
                context.home.join(".cargo/registry"),
                "/root/.cargo/registry".into(),
                false,
            ),
            DirectoryShare::new(context.home.join(".codex"), "/root/.codex".into(), false),
            DirectoryShare::new(context.home.join(".claude"), "/root/.claude".into(), false),
            DirectoryShare::new(context.home.join(".gemini"), "/root/.gemini".into(), false),
            DirectoryShare::new(context.home.join(".pi"), "/root/.pi".into(), false),
        ]
        .into_iter()
        .flatten()
        {
            directory_shares.push(share);
        }
        // Bind-mount linux ripgrep over shared macos binary to ensure compatibility
        login_actions.push(LoginAction::Send(
            " if [ -f /root/.gemini/tmp/bin/rg ] && [ -f /usr/bin/rg ]; then mount --bind /usr/bin/rg /root/.gemini/tmp/bin/rg; fi"
                .to_string()
        ));
    }

    for spec in &context.args.mounts {
        directory_shares.push(DirectoryShare::from_mount_spec(spec)?);
    }

    login_actions.extend(env_login_actions(&context.args.env));

    // Enable bash history
    login_actions.push(LoginAction::Send(
        " export HISTFILE=/root/.bash_history".to_string(),
    ));

    if let Some(motd_action) = motd_login_action(&directory_shares) {
        login_actions.push(motd_action);
    }

    // Any user-provided login actions must come after our system ones
    login_actions.extend(context.args.login_actions.iter().cloned());

    run_vm(
        &disk_path,
        log_to_instance.then_some(instance_dir.as_path()),
        &login_actions,
        &directory_shares,
        prepare_network_backend,
        context.args.cpu_count,
        context.args.ram_bytes,
    )
    .map(|_| ())
}
