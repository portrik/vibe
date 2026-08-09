use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use lexopt::prelude::*;

use crate::configuration::{
    BYTES_PER_MB, DEFAULT_CPU_COUNT, DEFAULT_EXPECT_TIMEOUT, DEFAULT_IMAGE_NAME, DEFAULT_RAM_BYTES,
};
use crate::image::assert_valid_image_name;
use crate::networking::NetworkMode;
use crate::provisioning::{LoginAction, provisioning_scripts_banner};
use crate::{BUILTIN_PROVISION_SCRIPTS, ProvisionScript};

#[derive(Clone)]
pub struct CliArgs {
    pub command: CliCommand,
    pub version: bool,
    pub help: bool,
    pub no_default_mounts: bool,
    pub env: HashMap<String, String>,
    pub mounts: Vec<String>,
    pub login_actions: Vec<LoginAction>,
    pub network_mode: NetworkMode,
    pub cpu_count: usize,
    pub ram_bytes: u64,
}

#[derive(Clone)]
pub enum CliCommand {
    Run {
        disk: Option<PathBuf>,
        image: String,
    },
    Provision {
        base: Option<String>,
        image: String,
        replace: bool,
        scripts: Vec<ProvisionScript>,
        cpu_count: usize,
        ram_bytes: u64,
    },
}

pub fn parse_cli() -> Result<CliArgs, Box<dyn std::error::Error>> {
    let mut parser = lexopt::Parser::from_env();
    let mut disk = None;
    let mut command = None;
    let mut image = DEFAULT_IMAGE_NAME.to_string();
    let mut image_seen = false;
    let mut version = false;
    let mut help = false;
    let mut no_default_mounts = false;
    let mut env_vars = HashMap::new();
    let mut mounts = Vec::new();
    let mut login_actions = Vec::new();
    let mut network_mode = NetworkMode::Nat;
    let mut cpu_count = DEFAULT_CPU_COUNT;
    let mut ram_bytes = DEFAULT_RAM_BYTES;

    while let Some(arg) = parser.next()? {
        match arg {
            Long("version") => version = true,
            Long("help") | Short('h') => help = true,
            Long("image") => {
                if image_seen {
                    return Err("Duplicate --image".into());
                }
                image_seen = true;
                image = os_to_string(parser.value()?, "--image")?;
                assert_valid_image_name(&image);
            }
            Long("no-default-mounts") => no_default_mounts = true,
            Long("env") => {
                let name = os_to_string(parser.value()?, "--env")?;
                assert!(
                    !env_vars.contains_key(&name),
                    "Duplicate --env value: {name}"
                );
                let value = env::var(&name).unwrap_or_else(|_| {
                    panic!("--env {name} is not set or is not valid UTF-8 in the host environment")
                });
                assert!(
                    !value.is_empty(),
                    "--env {name} is empty in the host environment"
                );
                env_vars.insert(name, value);
            }
            Long("cpus") => cpu_count = parse_cpu_count(&mut parser)?,
            Long("ram") => ram_bytes = parse_ram_size(&mut parser)?,
            Long("mount") => {
                mounts.push(os_to_string(parser.value()?, "--mount")?);
            }
            Long("network") => {
                let value = os_to_string(parser.value()?, "--network")?;
                network_mode = NetworkMode::parse(&value)?;
            }
            Long("script") => {
                let path = os_to_string(parser.value()?, "--script")?;
                let content = fs::read_to_string(&path)
                    .map_err(|err| format!("Failed to read script {path}: {err}"))?;
                login_actions.push(LoginAction::Script {
                    name: path,
                    content,
                });
            }
            Long("send") => {
                login_actions.push(LoginAction::Send(os_to_string(parser.value()?, "--send")?));
            }
            Long("expect") => {
                let text = os_to_string(parser.value()?, "--expect")?;
                let timeout = match parser.optional_value() {
                    Some(value) => Duration::from_secs(os_to_string(value, "--expect")?.parse()?),
                    None => DEFAULT_EXPECT_TIMEOUT,
                };
                login_actions.push(LoginAction::Expect { text, timeout });
            }
            Value(value) => {
                let value = os_to_string(value, "argument")?;
                if disk.is_none() && command.is_none() && value == "provision" {
                    command = Some(parse_provision_command(&mut parser)?);
                    break;
                }
                if disk.is_some() {
                    return Err("Only one disk path may be provided".into());
                }
                disk = Some(PathBuf::from(value));
            }
            _ => return Err(arg.unexpected().into()),
        }
    }

    Ok(CliArgs {
        command: match command {
            Some(command) => command,
            None => CliCommand::Run { disk, image },
        },
        version,
        help,
        no_default_mounts,
        env: env_vars,
        mounts,
        login_actions,
        network_mode,
        cpu_count,
        ram_bytes,
    })
}

fn os_to_string(value: OsString, flag: &str) -> Result<String, Box<dyn std::error::Error>> {
    value
        .into_string()
        .map_err(|_| format!("{flag} expects valid UTF-8").into())
}

fn parse_ram_size(
    parser: &mut lexopt::Parser,
) -> Result<u64, Box<dyn std::error::Error + 'static>> {
    let value: u64 = os_to_string(parser.value()?, "--ram")?.parse()?;
    if value == 0 {
        return Err("--ram must be >= 1".into());
    }
    Ok(value * BYTES_PER_MB)
}

fn parse_cpu_count(
    parser: &mut lexopt::Parser,
) -> Result<usize, Box<dyn std::error::Error + 'static>> {
    let value: usize = os_to_string(parser.value()?, "--cpus")?.parse()?;
    if value == 0 {
        return Err("--cpus must be >= 1".into());
    }
    Ok(value)
}

fn parse_provision_command(
    parser: &mut lexopt::Parser,
) -> Result<CliCommand, Box<dyn std::error::Error>> {
    let mut base = None;
    let mut image = DEFAULT_IMAGE_NAME.to_string();
    let mut image_seen = false;
    let mut replace = false;
    let mut scripts = Vec::new();
    let mut cpu_count = DEFAULT_CPU_COUNT;
    let mut ram_bytes = DEFAULT_RAM_BYTES;

    while let Some(arg) = parser.next()? {
        match arg {
            Long("base") => {
                if base.is_some() {
                    return Err("Duplicate --base".into());
                }
                base = Some(os_to_string(parser.value()?, "--base")?);
            }
            Long("image") => {
                if image_seen {
                    return Err("Duplicate --image".into());
                }
                image_seen = true;
                image = os_to_string(parser.value()?, "--image")?;
                assert_valid_image_name(&image);
            }
            Long("replace") => replace = true,
            Long("cpus") => cpu_count = parse_cpu_count(parser)?,
            Long("ram") => ram_bytes = parse_ram_size(parser)?,
            Value(value) => {
                let name = os_to_string(value, "provisioning script")?;
                let script = if let Some(name) = name.strip_prefix('@') {
                    BUILTIN_PROVISION_SCRIPTS
                        .iter()
                        .find(|script| script.name == name)
                        .cloned()
                        .ok_or_else(|| -> Box<dyn std::error::Error> {
                            format!(
                                "Unknown built-in provisioning script: @{name}\n\n{}",
                                provisioning_scripts_banner()
                            )
                            .into()
                        })?
                } else {
                    ProvisionScript {
                        content: Cow::Owned(fs::read_to_string(&name).map_err(|err| {
                            format!("Failed to read provisioning script {name}: {err}")
                        })?),
                        name: Cow::Owned(name),
                        description: Cow::Borrowed(""),
                    }
                };
                scripts.push(script);
            }
            _ => return Err(arg.unexpected().into()),
        }
    }

    Ok(CliCommand::Provision {
        base,
        image,
        replace,
        scripts,
        cpu_count,
        ram_bytes,
    })
}
