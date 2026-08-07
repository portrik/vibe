use std::{fmt, io, path::PathBuf};

use crate::{
    atomic_file::{PRIVATE_FILE_MODE, atomic_write, hex_decode, hex_encode, read_bounded_regular},
    networking::NetworkMode,
};

pub const DEFAULT_CPU_COUNT: usize = 2;
pub const DEFAULT_RAM_MB: u64 = 2048;
pub const MIN_RAM_MB: u64 = 256;
pub const MAX_RAM_MB: u64 = 1024 * 1024;
pub const MAX_CPU_COUNT: usize = 64;
pub const PLAN_VERSION: u32 = 1;
const MAX_PLAN_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SharePlan {
    pub host: PathBuf,
    pub guest: PathBuf,
    pub read_only: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedLaunchPlan {
    pub project_id: String,
    pub project_root: PathBuf,
    pub disk: PathBuf,
    pub image: String,
    pub cpu_count: usize,
    pub ram_mb: u64,
    pub network: NetworkMode,
    pub default_mounts: bool,
    pub shares: Vec<SharePlan>,
    pub guest_contract_version: u32,
    pub maintenance_format_version: u32,
    pub ssh_policy_version: u32,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RequestedConstraints {
    pub image: Option<String>,
    pub cpu_count: Option<usize>,
    pub ram_mb: Option<u64>,
    pub network: Option<NetworkMode>,
    pub default_mounts: Option<bool>,
    pub shares: Option<Vec<SharePlan>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigurationDiff {
    pub field: &'static str,
    pub active: String,
    pub requested: String,
}

impl fmt::Display for ConfigurationDiff {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "{}: active={}, requested={}",
            self.field, self.active, self.requested
        )
    }
}

impl ResolvedLaunchPlan {
    pub fn resolve(
        project_id: String,
        project_root: PathBuf,
        disk: PathBuf,
        requested: &RequestedConstraints,
        inherited: Option<&Self>,
        default_shares: Vec<SharePlan>,
    ) -> Self {
        let inherited = inherited.filter(|plan| plan.project_id == project_id);
        Self {
            project_id,
            project_root,
            disk,
            image: requested
                .image
                .clone()
                .or_else(|| inherited.map(|p| p.image.clone()))
                .unwrap_or_else(|| "default".into()),
            cpu_count: requested
                .cpu_count
                .or_else(|| inherited.map(|p| p.cpu_count))
                .unwrap_or(DEFAULT_CPU_COUNT),
            ram_mb: requested
                .ram_mb
                .or_else(|| inherited.map(|p| p.ram_mb))
                .unwrap_or(DEFAULT_RAM_MB),
            network: requested
                .network
                .clone()
                .or_else(|| inherited.map(|p| p.network.clone()))
                .unwrap_or(NetworkMode::Nat),
            default_mounts: requested
                .default_mounts
                .or_else(|| inherited.map(|p| p.default_mounts))
                .unwrap_or(true),
            shares: requested
                .shares
                .clone()
                .or_else(|| inherited.map(|p| p.shares.clone()))
                .unwrap_or(default_shares),
            guest_contract_version: 1,
            maintenance_format_version: 1,
            ssh_policy_version: 1,
        }
    }

    pub fn diff_constraints(&self, requested: &RequestedConstraints) -> Vec<ConfigurationDiff> {
        let mut diffs = Vec::new();
        macro_rules! compare {
            ($field:ident) => {
                if let Some(value) = &requested.$field {
                    if &self.$field != value {
                        diffs.push(ConfigurationDiff {
                            field: stringify!($field),
                            active: format!("{:?}", self.$field),
                            requested: format!("{value:?}"),
                        });
                    }
                }
            };
        }
        compare!(image);
        compare!(cpu_count);
        compare!(ram_mb);
        compare!(network);
        compare!(default_mounts);
        compare!(shares);
        diffs
    }

    pub fn render(&self) -> String {
        let mut output = format!(
            "plan_version={PLAN_VERSION}\nproject_id={}\nproject_root={}\ndisk={}\nimage={}\ncpus={}\nram_mb={}\nnetwork={}\ndefault_mounts={}\nguest_contract_version={}\nmaintenance_format_version={}\nssh_policy_version={}\n",
            self.project_id,
            hex_encode(self.project_root.as_os_str().as_encoded_bytes()),
            hex_encode(self.disk.as_os_str().as_encoded_bytes()),
            self.image,
            self.cpu_count,
            self.ram_mb,
            self.network.as_str(),
            self.default_mounts,
            self.guest_contract_version,
            self.maintenance_format_version,
            self.ssh_policy_version,
        );
        for share in &self.shares {
            output.push_str(&format!(
                "share={}:{}:{}\n",
                hex_encode(share.host.as_os_str().as_encoded_bytes()),
                hex_encode(share.guest.as_os_str().as_encoded_bytes()),
                if share.read_only { "ro" } else { "rw" }
            ));
        }
        output
    }

    pub fn write(&self, path: &std::path::Path) -> io::Result<()> {
        atomic_write(path, self.render().as_bytes(), PRIVATE_FILE_MODE)
    }

    pub fn read(path: &std::path::Path) -> io::Result<Self> {
        let bytes = read_bounded_regular(path, MAX_PLAN_BYTES)?;
        parse_plan(
            std::str::from_utf8(&bytes)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "plan is not UTF-8"))?,
        )
    }
}

pub fn render_pending(
    project_root: PathBuf,
    requested: &RequestedConstraints,
    default_shares: Vec<SharePlan>,
) -> io::Result<String> {
    validate_resources(
        requested.cpu_count.unwrap_or(DEFAULT_CPU_COUNT),
        requested.ram_mb.unwrap_or(DEFAULT_RAM_MB),
    )?;
    let plan = ResolvedLaunchPlan::resolve(
        "<pending-project-id-generated-on-start>".into(),
        project_root,
        PathBuf::from("<pending-host-state-disk-created-on-start>"),
        requested,
        None,
        default_shares,
    );
    let mut output = String::new();
    for line in plan.render().lines() {
        if line.starts_with("plan_version=") {
            output.push_str(line);
            output.push_str("\nproject_state=pending\n");
        } else if line.starts_with("disk=") {
            output.push_str("disk=<pending-host-state-disk-created-on-start>\n");
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    Ok(output)
}

pub fn validate_resources(cpu_count: usize, ram_mb: u64) -> io::Result<()> {
    if !(1..=MAX_CPU_COUNT).contains(&cpu_count) {
        return Err(invalid("CPU count must be between 1 and 64"));
    }
    if !(MIN_RAM_MB..=MAX_RAM_MB).contains(&ram_mb) {
        return Err(invalid("RAM must be between 256 MB and 1048576 MB"));
    }
    ram_mb
        .checked_mul(1024 * 1024)
        .ok_or_else(|| invalid("RAM byte size overflows"))?;
    Ok(())
}

fn parse_plan(text: &str) -> io::Result<ResolvedLaunchPlan> {
    let mut seen = std::collections::HashSet::new();
    let mut plan_version = false;
    let mut project_id = None;
    let mut project_root = None;
    let mut disk = None;
    let mut image = None;
    let mut cpu_count = None;
    let mut ram_mb = None;
    let mut network = None;
    let mut default_mounts = None;
    let mut guest_contract_version = None;
    let mut maintenance_format_version = None;
    let mut ssh_policy_version = None;
    let mut shares = Vec::new();
    for line in text.lines() {
        if line.len() > 8192 {
            return Err(invalid("plan line exceeds limit"));
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("malformed plan line"))?;
        if key != "share" && !seen.insert(key) {
            return Err(invalid("duplicate plan field"));
        }
        match key {
            "plan_version" if value == PLAN_VERSION.to_string() => plan_version = true,
            "project_id" => project_id = Some(value.to_owned()),
            "project_root" => project_root = Some(path_from_hex(value)?),
            "disk" => disk = Some(path_from_hex(value)?),
            "image" => image = Some(value.to_owned()),
            "cpus" => cpu_count = Some(value.parse().map_err(|_| invalid("invalid cpu count"))?),
            "ram_mb" => ram_mb = Some(value.parse().map_err(|_| invalid("invalid RAM"))?),
            "network" => {
                network =
                    Some(NetworkMode::parse(value).map_err(|error| invalid(&error.to_string()))?)
            }
            "default_mounts" => {
                default_mounts = Some(
                    value
                        .parse()
                        .map_err(|_| invalid("invalid default_mounts"))?,
                )
            }
            "guest_contract_version" => {
                guest_contract_version = Some(
                    value
                        .parse()
                        .map_err(|_| invalid("invalid guest contract"))?,
                )
            }
            "maintenance_format_version" => {
                maintenance_format_version = Some(
                    value
                        .parse()
                        .map_err(|_| invalid("invalid maintenance format"))?,
                )
            }
            "ssh_policy_version" => {
                ssh_policy_version = Some(value.parse().map_err(|_| invalid("invalid ssh policy"))?)
            }
            "share" => {
                if shares.len() >= 128 {
                    return Err(invalid("too many shares"));
                }
                let mut parts = value.split(':');
                let host = path_from_hex(parts.next().ok_or_else(|| invalid("invalid share"))?)?;
                let guest = path_from_hex(parts.next().ok_or_else(|| invalid("invalid share"))?)?;
                let read_only = match parts.next() {
                    Some("ro") => true,
                    Some("rw") => false,
                    _ => return Err(invalid("invalid share mode")),
                };
                if parts.next().is_some() {
                    return Err(invalid("invalid share"));
                }
                shares.push(SharePlan {
                    host,
                    guest,
                    read_only,
                });
            }
            _ => return Err(invalid("unknown or incompatible plan field")),
        }
    }
    if !plan_version {
        return Err(invalid("missing or incompatible plan version"));
    }
    let plan = ResolvedLaunchPlan {
        project_id: project_id.ok_or_else(|| invalid("missing project_id"))?,
        project_root: project_root.ok_or_else(|| invalid("missing project_root"))?,
        disk: disk.ok_or_else(|| invalid("missing disk"))?,
        image: image.ok_or_else(|| invalid("missing image"))?,
        cpu_count: cpu_count.ok_or_else(|| invalid("missing cpus"))?,
        ram_mb: ram_mb.ok_or_else(|| invalid("missing ram"))?,
        network: network.ok_or_else(|| invalid("missing network"))?,
        default_mounts: default_mounts.ok_or_else(|| invalid("missing default_mounts"))?,
        shares,
        guest_contract_version: guest_contract_version
            .ok_or_else(|| invalid("missing guest contract"))?,
        maintenance_format_version: maintenance_format_version
            .ok_or_else(|| invalid("missing maintenance format"))?,
        ssh_policy_version: ssh_policy_version.ok_or_else(|| invalid("missing ssh policy"))?,
    };
    validate_resources(plan.cpu_count, plan.ram_mb)?;
    Ok(plan)
}

fn path_from_hex(value: &str) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(std::ffi::OsString::from_vec(hex_decode(value, 64 * 1024)?).into())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> ResolvedLaunchPlan {
        ResolvedLaunchPlan::resolve(
            "00112233445566778899aabbccddeeff".into(),
            "/tmp/project".into(),
            "/tmp/disk".into(),
            &RequestedConstraints::default(),
            None,
            vec![],
        )
    }

    #[test]
    fn omitted_constraints_do_not_diff() {
        assert!(
            plan()
                .diff_constraints(&RequestedConstraints::default())
                .is_empty()
        );
    }

    #[test]
    fn only_explicit_mismatches_diff() {
        let request = RequestedConstraints {
            ram_mb: Some(4096),
            network: Some(NetworkMode::Nat),
            ..Default::default()
        };
        let diffs = plan().diff_constraints(&request);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].field, "ram_mb");
    }

    #[test]
    fn resource_bounds_are_checked() {
        assert!(validate_resources(0, DEFAULT_RAM_MB).is_err());
        assert!(validate_resources(MAX_CPU_COUNT + 1, DEFAULT_RAM_MB).is_err());
        assert!(validate_resources(DEFAULT_CPU_COUNT, MIN_RAM_MB - 1).is_err());
        assert!(validate_resources(DEFAULT_CPU_COUNT, MAX_RAM_MB + 1).is_err());
        validate_resources(MAX_CPU_COUNT, MAX_RAM_MB).unwrap();
    }

    #[test]
    fn pending_plan_has_explicit_non_authoritative_placeholders() {
        let rendered = render_pending(
            PathBuf::from("/tmp/fresh"),
            &RequestedConstraints::default(),
            Vec::new(),
        )
        .unwrap();
        assert!(rendered.contains("project_state=pending\n"));
        assert!(rendered.contains("project_id=<pending-project-id-generated-on-start>\n"));
        assert!(rendered.contains("disk=<pending-host-state-disk-created-on-start>\n"));
    }

    #[test]
    fn plan_round_trips_hostile_paths_without_secrets() {
        let mut value = plan();
        value.shares.push(SharePlan {
            host: PathBuf::from("/tmp/a\tb"),
            guest: PathBuf::from("/root/a\nb"),
            read_only: true,
        });
        let rendered = value.render();
        assert!(!rendered.contains("a\tb"));
        assert_eq!(parse_plan(&rendered).unwrap(), value);
    }
}
