use std::{ffi::OsString, io, path::PathBuf};

use crate::{
    launch_plan::{RequestedConstraints, SharePlan, validate_resources},
    networking::NetworkMode,
};

#[derive(Clone, Debug)]
pub struct ProvisionOptions {
    pub base: Option<String>,
    pub image: String,
    pub replace: bool,
    pub scripts: Vec<String>,
    pub cpu_count: usize,
    pub ram_mb: u64,
}

#[derive(Clone, Debug)]
pub enum Command {
    Start(RequestedConstraints),
    Plan(RequestedConstraints),
    Status,
    Logs,
    Stop,
    Restart(RequestedConstraints),
    Repair,
    Rekey,
    Provision(ProvisionOptions),
    Supervise {
        project_root: PathBuf,
        plan: PathBuf,
    },
    Help,
    Version,
}

pub fn parse_from<I>(arguments: I) -> io::Result<Command>
where
    I: IntoIterator<Item = OsString>,
{
    let mut values = arguments.into_iter();
    let _program = values.next();
    let values: Vec<String> = values
        .map(|value| {
            value
                .into_string()
                .map_err(|_| invalid("arguments must be valid UTF-8"))
        })
        .collect::<io::Result<_>>()?;
    if values
        .iter()
        .any(|value| value == "--help" || value == "-h")
    {
        return Ok(Command::Help);
    }
    if values.iter().any(|value| value == "--version") {
        return Ok(Command::Version);
    }

    let (name, start) = match values.first().map(String::as_str) {
        Some(value) if !value.starts_with('-') => (value, 1),
        _ => ("start", 0),
    };
    match name {
        "start" => Ok(Command::Start(parse_constraints(&values[start..])?)),
        "plan" => Ok(Command::Plan(parse_constraints(&values[start..])?)),
        "restart" => Ok(Command::Restart(parse_constraints(&values[start..])?)),
        "status" => {
            require_empty(&values[start..], name)?;
            Ok(Command::Status)
        }
        "logs" => {
            require_empty(&values[start..], name)?;
            Ok(Command::Logs)
        }
        "stop" => {
            require_empty(&values[start..], name)?;
            Ok(Command::Stop)
        }
        "repair" => {
            require_empty(&values[start..], name)?;
            Ok(Command::Repair)
        }
        "rekey" => {
            require_empty(&values[start..], name)?;
            Ok(Command::Rekey)
        }
        "provision" => Ok(Command::Provision(parse_provision(&values[start..])?)),
        "__supervise" => parse_supervise(&values[start..]),
        _ => Err(invalid(&format!("unknown command: {name}"))),
    }
}

fn parse_constraints(values: &[String]) -> io::Result<RequestedConstraints> {
    let mut result = RequestedConstraints::default();
    let mut mounts = Vec::new();
    let mut index = 0;
    while index < values.len() {
        match values[index].as_str() {
            "--image" => set_once(
                &mut result.image,
                value(values, &mut index, "--image")?,
                "--image",
            )?,
            "--cpus" => set_once(
                &mut result.cpu_count,
                positive(&value(values, &mut index, "--cpus")?, "--cpus")?,
                "--cpus",
            )?,
            "--ram" => set_once(
                &mut result.ram_mb,
                positive(&value(values, &mut index, "--ram")?, "--ram")?,
                "--ram",
            )?,
            "--network" => {
                let parsed = NetworkMode::parse(&value(values, &mut index, "--network")?)
                    .map_err(|error| invalid(&error.to_string()))?;
                set_once(&mut result.network, parsed, "--network")?;
            }
            "--no-default-mounts" => {
                if result.default_mounts.replace(false).is_some() {
                    return Err(invalid("duplicate --no-default-mounts"));
                }
                index += 1;
            }
            "--mount" => mounts.push(parse_mount(&value(values, &mut index, "--mount")?)?),
            "--send" | "--expect" | "--script" | "--env" => {
                return Err(invalid(
                    "serial run-mode options were removed; use native SSH",
                ));
            }
            other => return Err(invalid(&format!("unexpected start option: {other}"))),
        }
    }
    if let Some(image) = &result.image {
        validate_image_name(image)?;
    }
    validate_resources(
        result
            .cpu_count
            .unwrap_or(crate::launch_plan::DEFAULT_CPU_COUNT),
        result.ram_mb.unwrap_or(crate::launch_plan::DEFAULT_RAM_MB),
    )?;
    if !mounts.is_empty() {
        result.shares = Some(mounts);
    }
    Ok(result)
}

fn parse_mount(spec: &str) -> io::Result<SharePlan> {
    let parts: Vec<&str> = spec.split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts[0].is_empty() || parts[1].is_empty() {
        return Err(invalid("--mount expects HOST:GUEST[:read-only|read-write]"));
    }
    let host = PathBuf::from(parts[0]).canonicalize()?;
    if !host.is_dir() {
        return Err(invalid("mount host must be a directory"));
    }
    let guest = PathBuf::from(parts[1]);
    let guest_text = guest
        .to_str()
        .ok_or_else(|| invalid("mount guest must be UTF-8"))?;
    if !guest.is_absolute() || guest_text.contains(['\n', '\r', '\t', '\0', '\\']) {
        return Err(invalid("mount guest must be a safe absolute path"));
    }
    let read_only = match parts.get(2).copied() {
        None | Some("read-write") => false,
        Some("read-only") => true,
        _ => return Err(invalid("mount mode must be read-only or read-write")),
    };
    Ok(SharePlan {
        host,
        guest,
        read_only,
    })
}

fn parse_provision(values: &[String]) -> io::Result<ProvisionOptions> {
    let mut result = ProvisionOptions {
        base: None,
        image: "default".into(),
        replace: false,
        scripts: Vec::new(),
        cpu_count: 2,
        ram_mb: 2048,
    };
    let mut image_seen = false;
    let mut cpu_seen = false;
    let mut ram_seen = false;
    let mut index = 0;
    while index < values.len() {
        match values[index].as_str() {
            "--base" => {
                let next = value(values, &mut index, "--base")?;
                set_once(&mut result.base, next, "--base")?;
            }
            "--image" => {
                if image_seen {
                    return Err(invalid("duplicate --image"));
                }
                image_seen = true;
                result.image = value(values, &mut index, "--image")?;
            }
            "--replace" => {
                if result.replace {
                    return Err(invalid("duplicate --replace"));
                }
                result.replace = true;
                index += 1;
            }
            "--cpus" => {
                if cpu_seen {
                    return Err(invalid("duplicate --cpus"));
                }
                cpu_seen = true;
                result.cpu_count = positive(&value(values, &mut index, "--cpus")?, "--cpus")?;
            }
            "--ram" => {
                if ram_seen {
                    return Err(invalid("duplicate --ram"));
                }
                ram_seen = true;
                result.ram_mb = positive(&value(values, &mut index, "--ram")?, "--ram")?;
            }
            option if option.starts_with('-') => {
                return Err(invalid(&format!("unexpected provision option: {option}")));
            }
            script => {
                result.scripts.push(script.to_owned());
                index += 1;
            }
        }
    }
    validate_image_name(&result.image)?;
    validate_resources(result.cpu_count, result.ram_mb)?;
    Ok(result)
}

fn parse_supervise(values: &[String]) -> io::Result<Command> {
    if values.len() != 2 {
        return Err(invalid("invalid internal supervisor invocation"));
    }
    Ok(Command::Supervise {
        project_root: PathBuf::from(&values[0]),
        plan: PathBuf::from(&values[1]),
    })
}

fn value(values: &[String], index: &mut usize, option: &str) -> io::Result<String> {
    let result = values
        .get(*index + 1)
        .ok_or_else(|| invalid(&format!("{option} requires a value")))?
        .clone();
    *index += 2;
    Ok(result)
}

fn positive<T>(value: &str, option: &str) -> io::Result<T>
where
    T: std::str::FromStr + PartialEq + Default,
{
    let parsed = value
        .parse()
        .map_err(|_| invalid(&format!("invalid value for {option}")))?;
    if parsed == T::default() {
        return Err(invalid(&format!("{option} must be positive")));
    }
    Ok(parsed)
}

fn set_once<T>(slot: &mut Option<T>, value: T, option: &str) -> io::Result<()> {
    if slot.replace(value).is_some() {
        return Err(invalid(&format!("duplicate {option}")));
    }
    Ok(())
}

fn validate_image_name(value: &str) -> io::Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte == b'-' || byte == b'_' || byte.is_ascii_alphanumeric())
    {
        return Err(invalid(
            "image names may contain only ASCII letters, digits, dash, and underscore",
        ));
    }
    Ok(())
}

fn require_empty(values: &[String], command: &str) -> io::Result<()> {
    if values.is_empty() {
        Ok(())
    } else {
        Err(invalid(&format!("{command} takes no arguments")))
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub fn help() -> &'static str {
    r#"Viber manages one background Project VM and publishes a native SSH target.

Usage:
  viber [start] [--image NAME] [--cpus N] [--ram MB] [--network nat|vznat]
               [--no-default-mounts] [--mount HOST:GUEST[:read-only|read-write]]...
  viber plan [START OPTIONS]
  viber status | logs | stop | repair | rekey
  viber restart [START OPTIONS]
  viber provision [--base NAME|PATH] [--image NAME] [--replace]
                 [--cpus N] [--ram MB] [@built-in|SCRIPT]...

A bare `viber` starts or reuses the Project VM and prints its host-only SSH target.
Disconnecting SSH does not stop the VM. Run `viber stop` to shut it down.
Run-mode --send, --expect, --script, and --env have been removed; provisioning
script arguments remain supported by `viber provision`.
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(values: &[&str]) -> io::Result<Command> {
        parse_from(values.iter().map(OsString::from))
    }

    #[test]
    fn omitted_constraints_remain_omitted() {
        let Command::Start(requested) = parse(&["viber"]).unwrap() else {
            panic!()
        };
        assert_eq!(requested, RequestedConstraints::default());
    }

    #[test]
    fn removed_serial_options_are_rejected() {
        for option in ["--send", "--expect", "--script", "--env"] {
            assert!(
                parse(&["viber", option, "value"])
                    .unwrap_err()
                    .to_string()
                    .contains("removed")
            );
        }
    }

    #[test]
    fn resource_options_reject_unsafe_bounds() {
        assert!(parse(&["viber", "--cpus", "65"]).is_err());
        assert!(parse(&["viber", "--ram", "255"]).is_err());
        assert!(parse(&["viber", "provision", "--ram", "1048577"]).is_err());
    }

    #[test]
    fn provision_keeps_script_arguments() {
        let Command::Provision(options) =
            parse(&["viber", "provision", "@rust", "custom.sh"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(options.scripts, ["@rust", "custom.sh"]);
    }
}
