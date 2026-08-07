use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use crate::atomic_file::{
    PRIVATE_FILE_MODE, atomic_write, ensure_private_dir, hex_decode, hex_encode,
    read_bounded_regular,
};

pub const PROJECT_MARKER_DIR: &str = ".viber";
pub const PROJECT_MARKER_FILE: &str = "project-id";
pub const OLD_INSTANCE_FILE: &str = "instance.raw";
pub const PROJECT_ID_BYTES: usize = 16;
const RECORD_VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ProjectId(String);

impl ProjectId {
    pub fn parse(value: &str) -> io::Result<Self> {
        if value.len() != PROJECT_ID_BYTES * 2
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(invalid("malformed Project ID"));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0_u8; PROJECT_ID_BYTES];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Self::parse(&hex_encode(&bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn ssh_alias(&self) -> String {
        format!("viber-{}", self.0)
    }
}

#[derive(Clone, Debug)]
pub struct HostStore {
    pub root: PathBuf,
}

#[derive(Clone, Debug)]
pub struct ProjectPaths {
    pub root: PathBuf,
    pub record: PathBuf,
    pub disk: PathBuf,
    pub disk_metadata: PathBuf,
    pub active_plan: PathBuf,
    pub pending_dir: PathBuf,
    pub control_dir: PathBuf,
    pub status_dir: PathBuf,
    pub ssh_dir: PathBuf,
    pub socket: PathBuf,
    pub lock: PathBuf,
    pub launch_lock: PathBuf,
    pub logs: PathBuf,
    pub state: PathBuf,
    pub efi_variables: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub id: ProjectId,
    pub root: PathBuf,
    pub paths: ProjectPaths,
}

pub struct ProjectLock {
    file: File,
}

impl HostStore {
    pub fn locate() -> io::Result<Self> {
        let root = match env::var_os("XDG_STATE_HOME") {
            Some(value) => PathBuf::from(value).join("viber"),
            None => PathBuf::from(env::var_os("HOME").ok_or_else(|| invalid("HOME is unset"))?)
                .join(".local/state/viber"),
        };
        Ok(Self { root })
    }

    pub fn discover() -> io::Result<Self> {
        let store = Self::locate()?;
        ensure_private_dir(&store.root)?;
        ensure_private_dir(&store.root.join("projects"))?;
        Ok(store)
    }

    pub fn cache_dir() -> io::Result<PathBuf> {
        let path = match env::var_os("XDG_CACHE_HOME") {
            Some(value) => PathBuf::from(value).join("viber"),
            None => PathBuf::from(env::var_os("HOME").ok_or_else(|| invalid("HOME is unset"))?)
                .join(".cache/viber"),
        };
        ensure_private_dir(&path)?;
        Ok(path)
    }

    pub fn paths(&self, id: &ProjectId) -> ProjectPaths {
        let root = self.root.join("projects").join(id.as_str());
        ProjectPaths {
            record: root.join("record"),
            disk: root.join("instance.raw"),
            disk_metadata: root.join("disk.meta"),
            active_plan: root.join("active-plan"),
            pending_dir: root.join("pending"),
            control_dir: root.join("control"),
            status_dir: root.join("guest-status"),
            ssh_dir: root.join("ssh"),
            socket: root.join("supervisor.sock"),
            lock: root.join("supervisor.lock"),
            launch_lock: root.join("launch.lock"),
            logs: root.join("logs"),
            state: root.join("state"),
            efi_variables: root.join("efi-variables"),
            root,
        }
    }

    /// Resolve a Project marker against the authoritative host registry.
    pub fn resolve(&self, root: &Path, create: bool) -> io::Result<Project> {
        self.resolve_impl(root, create, true)
    }

    /// Resolve without creating files, repairing permissions, or updating a moved record.
    pub fn resolve_readonly(&self, root: &Path) -> io::Result<Project> {
        self.resolve_impl(root, false, false)
    }

    fn resolve_impl(&self, root: &Path, create: bool, mutate: bool) -> io::Result<Project> {
        let root = root.canonicalize()?;
        detect_incompatible_project_disk(&root)?;
        let marker_dir = root.join(PROJECT_MARKER_DIR);
        if marker_dir.exists() && !fs::symlink_metadata(&marker_dir)?.file_type().is_dir() {
            return Err(invalid(".viber must be a real directory, not a link"));
        }
        let marker = marker_dir.join(PROJECT_MARKER_FILE);
        let (id, generated_here) = if marker.exists() {
            let value = read_marker(&marker)?;
            (ProjectId::parse(&value)?, false)
        } else if create {
            fs::create_dir(&marker_dir).or_else(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(error)
                }
            })?;
            let candidate = ProjectId::generate()?;
            match write_new_marker(&marker, &candidate) {
                Ok(()) => (candidate, true),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let value = read_marker(&marker)?;
                    (ProjectId::parse(&value)?, false)
                }
                Err(error) => return Err(error),
            }
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Project has no Viber identity",
            ));
        };
        let paths = self.paths(&id);
        if create && !generated_here && !paths.record.exists() {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !paths.record.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
        if paths.record.exists() {
            let registered = read_record(&paths.record, &id)?;
            if registered != root {
                if registered.exists() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "Project ID {} is claimed by both {} and {}. Run `viber rekey` in the copied Project.",
                            id.as_str(),
                            registered.display(),
                            root.display()
                        ),
                    ));
                }
                if mutate {
                    write_record(&paths.record, &id, &root)?;
                }
            }
        } else if create && generated_here {
            ensure_private_dir(&paths.root)?;
            write_record(&paths.record, &id, &root)?;
        } else {
            return Err(invalid(
                "Project marker is unknown to the host registry; refusing to adopt an untrusted identity. Run `viber rekey` only if this is an intentional copy",
            ));
        }
        if mutate {
            ensure_project_dirs(&paths)?;
        }
        Ok(Project { id, root, paths })
    }

    /// Resolve the marker's authoritative host record without requiring that
    /// the record currently points at this path. Rekey uses this to ensure a
    /// copied Project cannot abandon an identity whose VM still owns its lock.
    pub fn authoritative_claim(&self, root: &Path) -> io::Result<Project> {
        let root = root.canonicalize()?;
        let marker = root.join(PROJECT_MARKER_DIR).join(PROJECT_MARKER_FILE);
        let id = ProjectId::parse(&read_marker(&marker)?)?;
        let paths = self.paths(&id);
        read_record(&paths.record, &id)?;
        Ok(Project { id, root, paths })
    }

    pub fn rekey(&self, root: &Path) -> io::Result<Project> {
        let root = root.canonicalize()?;
        detect_incompatible_project_disk(&root)?;
        let marker_dir = root.join(PROJECT_MARKER_DIR);
        if marker_dir.exists() && !fs::symlink_metadata(&marker_dir)?.file_type().is_dir() {
            return Err(invalid(".viber must be a real directory"));
        }
        fs::create_dir_all(&marker_dir)?;
        let id = ProjectId::generate()?;
        let paths = self.paths(&id);
        ensure_project_dirs(&paths)?;
        write_record(&paths.record, &id, &root)?;
        atomic_write(
            &marker_dir.join(PROJECT_MARKER_FILE),
            format!("{}\n", id.as_str()).as_bytes(),
            PRIVATE_FILE_MODE,
        )?;
        Ok(Project { id, root, paths })
    }
}

impl ProjectLock {
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let file = open_lock(path)?;
        loop {
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if result == 0 {
                return Ok(Self { file });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = open_lock(path)?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            Ok(Some(Self { file }))
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }

    pub fn as_raw_fd(&self) -> i32 {
        self.file.as_raw_fd()
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(invalid("lock path is not a regular file"));
    }
    Ok(file)
}

pub fn detect_incompatible_project_disk(root: &Path) -> io::Result<()> {
    let old = root.join(PROJECT_MARKER_DIR).join(OLD_INSTANCE_FILE);
    if old.exists() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Incompatible pre-SSH disk detected at {}. Viber did not modify it. Back it up with `mv '{}' '{}.pre-ssh-backup'`, then run Viber again to create a new Project VM.",
                old.display(),
                old.display(),
                old.display()
            ),
        ));
    }
    Ok(())
}

pub fn write_compatible_disk_metadata(
    path: &Path,
    project_id: Option<&ProjectId>,
) -> io::Result<()> {
    let owner = project_id.map_or("template", ProjectId::as_str);
    atomic_write(
        path,
        format!("version=1\nowner={owner}\n").as_bytes(),
        PRIVATE_FILE_MODE,
    )
}

pub fn require_compatible_disk(path: &Path) -> io::Result<()> {
    let bytes = read_bounded_regular(path, 1024)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid("disk metadata is not UTF-8"))?;
    let mut version = None;
    let mut owner = None;
    for line in text.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("malformed disk metadata"))?;
        match key {
            "version" if version.replace(value).is_none() => {}
            "owner" if owner.replace(value).is_none() => {}
            _ => return Err(invalid("unknown or duplicate disk metadata field")),
        }
    }
    if version != Some("1") || owner.is_none() {
        return Err(invalid(
            "disk is incompatible with the native-SSH guest contract; preserve it and explicitly reprovision",
        ));
    }
    Ok(())
}

pub fn require_compatible_disk_for(path: &Path, expected_owner: &str) -> io::Result<()> {
    require_compatible_disk(path)?;
    let bytes = read_bounded_regular(path, 1024)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid("disk metadata is not UTF-8"))?;
    if !text
        .lines()
        .any(|line| line == format!("owner={expected_owner}"))
    {
        return Err(invalid("disk compatibility metadata has the wrong owner"));
    }
    Ok(())
}

fn ensure_project_dirs(paths: &ProjectPaths) -> io::Result<()> {
    for path in [
        &paths.root,
        &paths.pending_dir,
        &paths.control_dir,
        &paths.status_dir,
        &paths.ssh_dir,
        &paths.logs,
    ] {
        ensure_private_dir(path)?;
    }
    Ok(())
}

fn write_new_marker(path: &Path, id: &ProjectId) -> io::Result<()> {
    use std::io::Write as _;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "marker has no parent"))?;
    let temporary = path.with_file_name(format!(".project-id.{}.tmp", id.as_str()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                io::Error::other("temporary Project marker collision")
            } else {
                error
            }
        })?;
    let result = (|| {
        file.write_all(format!("{}\n", id.as_str()).as_bytes())?;
        file.sync_all()?;
        fs::hard_link(&temporary, path)?;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(parent)?
            .sync_all()
    })();
    let _ = fs::remove_file(temporary);
    result
}

fn read_marker(path: &Path) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() || metadata.len() > 128 {
        return Err(invalid("invalid Project marker"));
    }
    let mut value = String::new();
    file.take(129).read_to_string(&mut value)?;
    if value.ends_with('\n') {
        value.pop();
    }
    if value.contains(['\n', '\r', '\0']) {
        return Err(invalid("invalid Project marker contents"));
    }
    Ok(value)
}

fn write_record(path: &Path, id: &ProjectId, root: &Path) -> io::Result<()> {
    let bytes = root.as_os_str().as_encoded_bytes();
    atomic_write(
        path,
        format!(
            "version={RECORD_VERSION}\nid={}\npath={}\n",
            id.as_str(),
            hex_encode(bytes)
        )
        .as_bytes(),
        PRIVATE_FILE_MODE,
    )
}

fn read_record(path: &Path, id: &ProjectId) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let bytes = read_bounded_regular(path, 128 * 1024)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid("registry record is not UTF-8"))?;
    let mut seen = std::collections::HashSet::new();
    let mut version = false;
    let mut record_id = None;
    let mut root = None;
    for line in text.lines() {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("malformed registry record"))?;
        if !seen.insert(key) {
            return Err(invalid("duplicate registry field"));
        }
        match key {
            "version" => version = value == RECORD_VERSION.to_string(),
            "id" => record_id = Some(ProjectId::parse(value)?),
            "path" => {
                root = Some(PathBuf::from(std::ffi::OsString::from_vec(hex_decode(
                    value,
                    64 * 1024,
                )?)))
            }
            _ => return Err(invalid("unknown registry field")),
        }
    }
    if !version || record_id.as_ref() != Some(id) {
        return Err(invalid("registry identity mismatch"));
    }
    root.ok_or_else(|| invalid("registry path missing"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn root(label: &str) -> PathBuf {
        let path = env::temp_dir().join(format!(
            "viber-project-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn old_disk_is_never_overwritten() {
        let project = root("old");
        fs::create_dir(project.join(".viber")).unwrap();
        fs::write(project.join(".viber/instance.raw"), b"precious").unwrap();
        let error = detect_incompatible_project_disk(&project).unwrap_err();
        assert!(error.to_string().contains("did not modify"));
        assert_eq!(
            fs::read(project.join(".viber/instance.raw")).unwrap(),
            b"precious"
        );
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn production_vibe_state_is_ignored_and_left_untouched() {
        let registry = root("registry-production-vibe");
        let project = root("production-vibe");
        let production_disk = project.join(".vibe/instance.raw");
        fs::create_dir_all(production_disk.parent().unwrap()).unwrap();
        fs::write(&production_disk, b"production-vibe-disk").unwrap();
        fs::create_dir_all(registry.join("projects")).unwrap();

        let resolved = HostStore {
            root: registry.clone(),
        }
        .resolve(&project, true)
        .unwrap();

        assert!(project.join(".viber/project-id").is_file());
        assert_eq!(fs::read(&production_disk).unwrap(), b"production-vibe-disk");
        assert_eq!(resolved.root, project.canonicalize().unwrap());
        fs::remove_dir_all(project).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn project_ids_are_strict() {
        assert!(ProjectId::parse("00").is_err());
        assert!(ProjectId::parse("GG112233445566778899aabbccddeeff").is_err());
    }

    #[test]
    fn lock_is_exclusive() {
        let dir = root("lock");
        let path = dir.join("lock");
        let first = ProjectLock::try_acquire(&path).unwrap().unwrap();
        assert!(ProjectLock::try_acquire(&path).unwrap().is_none());
        drop(first);
        assert!(ProjectLock::try_acquire(&path).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_coordination_lock_is_distinct_from_supervisor_ownership() {
        let registry = root("registry-distinct-locks");
        let project_root = root("distinct-locks");
        let store = HostStore {
            root: registry.clone(),
        };
        fs::create_dir_all(registry.join("projects")).unwrap();
        let project = store.resolve(&project_root, true).unwrap();
        let launch = ProjectLock::try_acquire(&project.paths.launch_lock)
            .unwrap()
            .unwrap();
        let supervisor = ProjectLock::try_acquire(&project.paths.lock)
            .unwrap()
            .unwrap();
        assert_ne!(project.paths.launch_lock, project.paths.lock);
        drop(launch);
        drop(supervisor);
        fs::remove_dir_all(project_root).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn moved_project_keeps_identity_and_updates_registry() {
        let registry = root("registry-move");
        let original = root("original");
        let store = HostStore {
            root: registry.clone(),
        };
        fs::create_dir_all(registry.join("projects")).unwrap();
        let created = store.resolve(&original, true).unwrap();
        let moved = original.with_file_name(format!("viber-moved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&moved);
        fs::rename(&original, &moved).unwrap();
        let resolved = store.resolve(&moved, false).unwrap();
        assert_eq!(resolved.id, created.id);
        assert_eq!(
            read_record(&resolved.paths.record, &resolved.id).unwrap(),
            moved.canonicalize().unwrap()
        );
        fs::remove_dir_all(moved).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn copied_project_conflicts_until_rekeyed() {
        let registry = root("registry-copy");
        let original = root("copy-original");
        let copy = root("copy-target");
        let store = HostStore {
            root: registry.clone(),
        };
        fs::create_dir_all(registry.join("projects")).unwrap();
        let created = store.resolve(&original, true).unwrap();
        fs::create_dir(copy.join(".viber")).unwrap();
        fs::copy(
            original.join(".viber/project-id"),
            copy.join(".viber/project-id"),
        )
        .unwrap();
        assert!(
            store
                .resolve(&copy, false)
                .unwrap_err()
                .to_string()
                .contains("claimed by both")
        );
        let rekeyed = store.rekey(&copy).unwrap();
        assert_ne!(rekeyed.id, created.id);
        fs::remove_dir_all(original).unwrap();
        fs::remove_dir_all(copy).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn concurrent_creation_uses_only_the_winners_generated_identity() {
        let registry = root("registry-concurrent-create");
        let project = root("concurrent-create");
        fs::create_dir_all(registry.join("projects")).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let registry = registry.clone();
            let project = project.clone();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                HostStore { root: registry }.resolve(&project, true)
            }));
        }
        let projects: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap().unwrap())
            .collect();
        assert!(projects.iter().all(|value| value.id == projects[0].id));
        fs::remove_dir_all(project).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn readonly_resolution_of_fresh_project_has_no_side_effects() {
        let registry = root("registry-readonly-fresh");
        let project = root("readonly-fresh");
        fs::remove_dir_all(&registry).unwrap();
        let store = HostStore {
            root: registry.clone(),
        };
        assert_eq!(
            store.resolve_readonly(&project).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!project.join(".viber").exists());
        assert!(!registry.exists());
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn unknown_marker_is_never_adopted_during_create() {
        let registry = root("registry-unknown");
        let project = root("unknown-claim");
        let store = HostStore {
            root: registry.clone(),
        };
        fs::create_dir_all(registry.join("projects")).unwrap();
        fs::create_dir(project.join(".viber")).unwrap();
        fs::write(
            project.join(".viber/project-id"),
            b"00112233445566778899aabbccddeeff\n",
        )
        .unwrap();
        let error = store.resolve(&project, true).unwrap_err();
        assert!(error.to_string().contains("refusing to adopt"));
        assert!(
            !registry
                .join("projects/00112233445566778899aabbccddeeff")
                .exists()
        );
        fs::remove_dir_all(project).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn malformed_marker_fails_closed_during_create() {
        let registry = root("registry-malformed");
        let project = root("malformed-claim");
        let store = HostStore {
            root: registry.clone(),
        };
        fs::create_dir_all(registry.join("projects")).unwrap();
        fs::create_dir(project.join(".viber")).unwrap();
        fs::write(project.join(".viber/project-id"), b"not-an-id\n").unwrap();
        assert!(store.resolve(&project, true).is_err());
        assert!(
            fs::read_dir(registry.join("projects"))
                .unwrap()
                .next()
                .is_none()
        );
        fs::remove_dir_all(project).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn authoritative_claim_survives_a_copy_conflict_for_lock_checks() {
        let registry = root("registry-authoritative-claim");
        let original = root("claim-original");
        let copy = root("claim-copy");
        let store = HostStore {
            root: registry.clone(),
        };
        fs::create_dir_all(registry.join("projects")).unwrap();
        let created = store.resolve(&original, true).unwrap();
        fs::create_dir(copy.join(".viber")).unwrap();
        fs::copy(
            original.join(".viber/project-id"),
            copy.join(".viber/project-id"),
        )
        .unwrap();
        assert!(store.resolve(&copy, false).is_err());
        let claim = store.authoritative_claim(&copy).unwrap();
        assert_eq!(claim.id, created.id);
        assert_eq!(claim.paths.lock, created.paths.lock);
        fs::remove_dir_all(original).unwrap();
        fs::remove_dir_all(copy).unwrap();
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn compatibility_metadata_is_owner_specific() {
        let dir = root("metadata");
        let path = dir.join("disk.meta");
        let id = ProjectId::parse("00112233445566778899aabbccddeeff").unwrap();
        write_compatible_disk_metadata(&path, Some(&id)).unwrap();
        require_compatible_disk_for(&path, id.as_str()).unwrap();
        assert!(require_compatible_disk_for(&path, "template").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
