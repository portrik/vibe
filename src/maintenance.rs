//! Deterministic maintenance artifacts and bounded Debian package parsing.
//!
//! This is the host-independent part of the maintenance-VM spike. It deliberately
//! does not download packages or launch a VM.

use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

const NEWC_MAGIC: &[u8] = b"070701";
const NEWC_HEADER_LEN: usize = 110;
const TRAILER: &str = "TRAILER!!!";
const SHA256_OUTPUT_LIMIT: u64 = 4096;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A download which is immutable because both its length and digest are pinned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedInput {
    pub name: &'static str,
    pub url: &'static str,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// Compile-time-pinned inputs plus the builder format which interprets them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedInputManifest {
    pub builder_format_version: u32,
    pub inputs: &'static [PinnedInput],
}

impl PinnedInputManifest {
    /// A deterministic, filename-safe cache key containing no mutable URL state.
    pub fn cache_key(&self) -> io::Result<String> {
        if self.builder_format_version == 0 || self.inputs.is_empty() || self.inputs.len() > 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid pinned input manifest bounds",
            ));
        }
        let mut key = format!("maintenance-v{}", self.builder_format_version);
        for input in self.inputs {
            key.push('-');
            for byte in input.sha256 {
                write!(key, "{byte:02x}").expect("writing to String cannot fail");
            }
        }
        Ok(key)
    }
}

/// The intentionally narrow boundary to host-provided artifact tools.
///
/// Callers cannot use this interface to run arbitrary commands. Production uses
/// the fixed `/usr/bin/shasum` path; tests can provide a deterministic substitute.
pub trait HostToolBoundary {
    fn sha256(&self, file: &File) -> io::Result<[u8; 32]>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHostTools;

impl HostToolBoundary for SystemHostTools {
    fn sha256(&self, file: &File) -> io::Result<[u8; 32]> {
        let mut child = Command::new("/usr/bin/shasum")
            .args(["-a", "256"])
            .stdin(Stdio::from(file.try_clone()?))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .expect("piped stdout")
            .take(SHA256_OUTPUT_LIMIT + 1)
            .read_to_end(&mut output)?;
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "/usr/bin/shasum exited with {status}"
            )));
        }
        if output.len() as u64 > SHA256_OUTPUT_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shasum output exceeds limit",
            ));
        }
        parse_shasum_output(&output)
    }
}

#[derive(Debug)]
pub struct VerifiedInput {
    file: File,
}

impl VerifiedInput {
    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn into_file(self) -> File {
        self.file
    }
}

impl PinnedInput {
    /// Open and verify a regular file, retaining the verified descriptor to avoid
    /// a path replacement between verification and extraction.
    pub fn open_verified(
        &self,
        path: &Path,
        tools: &impl HostToolBoundary,
    ) -> io::Result<VerifiedInput> {
        let path_metadata = fs::symlink_metadata(path)?;
        if !path_metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pinned input is not a regular file",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file()
            || metadata.dev() != path_metadata.dev()
            || metadata.ino() != path_metadata.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pinned input changed while it was opened",
            ));
        }
        if metadata.len() != self.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} has size {}, expected {}",
                    self.name,
                    metadata.len(),
                    self.size
                ),
            ));
        }
        let actual = tools.sha256(&file)?;
        if !constant_time_eq(&actual, &self.sha256) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} failed SHA-256 verification", self.name),
            ));
        }
        Ok(VerifiedInput { file })
    }
}

fn parse_shasum_output(output: &[u8]) -> io::Result<[u8; 32]> {
    if output.len() != 68
        || output[64] != b' '
        || !matches!(output[65], b' ' | b'*')
        || &output[66..] != b"-\n"
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed shasum output",
        ));
    }
    let mut digest = [0; 32];
    for (index, pair) in output[..64].chunks_exact(2).enumerate() {
        digest[index] = (hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?;
    }
    Ok(digest)
}

fn hex_nibble(byte: u8) -> io::Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "non-hexadecimal digest",
        )),
    }
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0_u8, |different, (a, b)| different | (a ^ b))
        == 0
}

#[derive(Clone, Copy, Debug)]
pub struct ArchiveLimits {
    pub max_members: usize,
    pub max_member_size: usize,
    pub max_total_size: usize,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_members: 16,
            max_member_size: 512 * 1024 * 1024,
            max_total_size: 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArMember<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

#[derive(Debug, Eq, PartialEq)]
pub enum ArchiveError {
    InvalidMagic,
    Truncated,
    MalformedHeader,
    UnsafeName,
    DuplicateMember,
    SpecialFile,
    LimitExceeded,
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}",
            match self {
                Self::InvalidMagic => "invalid ar magic",
                Self::Truncated => "truncated ar archive",
                Self::MalformedHeader => "malformed ar header",
                Self::UnsafeName => "unsafe ar member name",
                Self::DuplicateMember => "duplicate ar member",
                Self::SpecialFile => "special ar member",
                Self::LimitExceeded => "ar archive exceeds configured limits",
            }
        )
    }
}

impl std::error::Error for ArchiveError {}

/// Parse the simple System V ar form used by Debian packages.
///
/// GNU/BSD extended names, symbol tables, absolute/traversing names, duplicate
/// members, and non-regular mode bits are rejected rather than interpreted.
pub fn parse_debian_ar(
    archive: &[u8],
    limits: ArchiveLimits,
) -> Result<Vec<ArMember<'_>>, ArchiveError> {
    if !archive.starts_with(b"!<arch>\n") {
        return Err(ArchiveError::InvalidMagic);
    }
    let mut cursor = 8_usize;
    let mut total = 0_usize;
    let mut names = HashSet::new();
    let mut members = Vec::new();

    while cursor < archive.len() {
        if members.len() >= limits.max_members {
            return Err(ArchiveError::LimitExceeded);
        }
        let header_end = cursor.checked_add(60).ok_or(ArchiveError::LimitExceeded)?;
        let header = archive
            .get(cursor..header_end)
            .ok_or(ArchiveError::Truncated)?;
        if &header[58..60] != b"`\n" {
            return Err(ArchiveError::MalformedHeader);
        }

        let raw_name = parse_text_field(&header[..16])?;
        if raw_name.starts_with("#1/") {
            return Err(ArchiveError::UnsafeName);
        }
        let name = raw_name.strip_suffix('/').unwrap_or(raw_name);
        validate_relative_name(name).map_err(|_| ArchiveError::UnsafeName)?;
        if !names.insert(name) {
            return Err(ArchiveError::DuplicateMember);
        }

        parse_decimal_field(&header[16..28])?;
        parse_decimal_field(&header[28..34])?;
        parse_decimal_field(&header[34..40])?;
        let mode = parse_octal_field(&header[40..48])?;
        let file_type = mode & 0o170000;
        if file_type != 0 && file_type != 0o100000 {
            return Err(ArchiveError::SpecialFile);
        }
        let size = parse_decimal_field(&header[48..58])?;
        if size > limits.max_member_size {
            return Err(ArchiveError::LimitExceeded);
        }
        total = total.checked_add(size).ok_or(ArchiveError::LimitExceeded)?;
        if total > limits.max_total_size {
            return Err(ArchiveError::LimitExceeded);
        }

        cursor = header_end;
        let data_end = cursor
            .checked_add(size)
            .ok_or(ArchiveError::LimitExceeded)?;
        let data = archive
            .get(cursor..data_end)
            .ok_or(ArchiveError::Truncated)?;
        members.push(ArMember { name, data });
        cursor = data_end;
        if !cursor.is_multiple_of(2) {
            if archive.get(cursor) != Some(&b'\n') {
                return Err(ArchiveError::MalformedHeader);
            }
            cursor += 1;
        }
    }
    Ok(members)
}

fn parse_text_field(field: &[u8]) -> Result<&str, ArchiveError> {
    let text = std::str::from_utf8(field).map_err(|_| ArchiveError::MalformedHeader)?;
    let text = text.trim_end_matches(' ');
    if text.is_empty() {
        return Err(ArchiveError::MalformedHeader);
    }
    Ok(text)
}

fn parse_decimal_field(field: &[u8]) -> Result<usize, ArchiveError> {
    let text = parse_text_field(field)?;
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ArchiveError::MalformedHeader);
    }
    text.parse().map_err(|_| ArchiveError::LimitExceeded)
}

fn parse_octal_field(field: &[u8]) -> Result<u32, ArchiveError> {
    let text = parse_text_field(field)?;
    if !text.bytes().all(|byte| matches!(byte, b'0'..=b'7')) {
        return Err(ArchiveError::MalformedHeader);
    }
    u32::from_str_radix(text, 8).map_err(|_| ArchiveError::MalformedHeader)
}

fn validate_relative_name(path: &str) -> Result<(), ()> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains(['\0', '\\', '*', '?', '[', ']'])
        || path.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(());
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(());
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InitramfsEntryKind {
    Directory,
    File(Vec<u8>),
    Symlink(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitramfsEntry {
    pub path: String,
    pub mode: u16,
    pub kind: InitramfsEntryKind,
}

impl InitramfsEntry {
    pub fn directory(path: impl Into<String>, mode: u16) -> Self {
        Self {
            path: path.into(),
            mode,
            kind: InitramfsEntryKind::Directory,
        }
    }

    pub fn file(path: impl Into<String>, mode: u16, data: Vec<u8>) -> Self {
        Self {
            path: path.into(),
            mode,
            kind: InitramfsEntryKind::File(data),
        }
    }

    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            mode: 0o777,
            kind: InitramfsEntryKind::Symlink(target.into()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct InitramfsLimits {
    pub max_entries: usize,
    pub max_file_size: usize,
    pub max_archive_size: usize,
}

impl Default for InitramfsLimits {
    fn default() -> Self {
        Self {
            max_entries: 4096,
            max_file_size: 128 * 1024 * 1024,
            max_archive_size: 512 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum InitramfsError {
    UnsafePath,
    UnsafeLink,
    DuplicateEntry,
    InvalidMode,
    LimitExceeded,
}

impl fmt::Display for InitramfsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}",
            match self {
                Self::UnsafePath => "unsafe initramfs path",
                Self::UnsafeLink => "unsafe initramfs symlink",
                Self::DuplicateEntry => "duplicate initramfs entry",
                Self::InvalidMode => "invalid initramfs permission mode",
                Self::LimitExceeded => "initramfs exceeds configured limits",
            }
        )
    }
}

impl std::error::Error for InitramfsError {}

/// Generate a canonical uncompressed `newc` archive.
///
/// Entries are sorted by path. Inodes, ownership, timestamps, device numbers,
/// and final 512-byte padding are deterministic. Only directories, regular files,
/// and root-contained relative symlinks can be represented by this API.
pub fn build_newc(
    mut entries: Vec<InitramfsEntry>,
    limits: InitramfsLimits,
) -> Result<Vec<u8>, InitramfsError> {
    if entries.len() > limits.max_entries {
        return Err(InitramfsError::LimitExceeded);
    }
    entries.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let mut prior: Option<&str> = None;
    for entry in &entries {
        validate_relative_name(&entry.path).map_err(|_| InitramfsError::UnsafePath)?;
        if prior == Some(&entry.path) {
            return Err(InitramfsError::DuplicateEntry);
        }
        prior = Some(&entry.path);
        if entry.mode & !0o7777 != 0 {
            return Err(InitramfsError::InvalidMode);
        }
        match &entry.kind {
            InitramfsEntryKind::File(data) if data.len() > limits.max_file_size => {
                return Err(InitramfsError::LimitExceeded);
            }
            InitramfsEntryKind::Symlink(target) => {
                if target.len() > limits.max_file_size {
                    return Err(InitramfsError::LimitExceeded);
                }
                validate_link(&entry.path, target)?;
            }
            _ => {}
        }
    }

    let mut output = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let inode = u32::try_from(index + 1).map_err(|_| InitramfsError::LimitExceeded)?;
        append_newc_entry(&mut output, inode, entry, limits)?;
    }
    append_record(
        &mut output,
        0,
        0,
        1,
        TRAILER.as_bytes(),
        &[],
        limits.max_archive_size,
    )?;
    let padded = align_up(output.len(), 512).ok_or(InitramfsError::LimitExceeded)?;
    if padded > limits.max_archive_size {
        return Err(InitramfsError::LimitExceeded);
    }
    output.resize(padded, 0);
    Ok(output)
}

fn validate_link(path: &str, target: &str) -> Result<(), InitramfsError> {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains('\0')
        || target.contains('\\')
    {
        return Err(InitramfsError::UnsafeLink);
    }
    let mut depth = path.split('/').count() - 1;
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                depth = depth.checked_sub(1).ok_or(InitramfsError::UnsafeLink)?;
            }
            _ => {
                depth = depth.checked_add(1).ok_or(InitramfsError::LimitExceeded)?;
            }
        }
    }
    Ok(())
}

fn append_newc_entry(
    output: &mut Vec<u8>,
    inode: u32,
    entry: &InitramfsEntry,
    limits: InitramfsLimits,
) -> Result<(), InitramfsError> {
    let (file_type, nlink, data): (u32, u32, &[u8]) = match &entry.kind {
        InitramfsEntryKind::Directory => (0o040000, 2, &[]),
        InitramfsEntryKind::File(data) => (0o100000, 1, data),
        InitramfsEntryKind::Symlink(target) => (0o120000, 1, target.as_bytes()),
    };
    append_record(
        output,
        inode,
        file_type | u32::from(entry.mode),
        nlink,
        entry.path.as_bytes(),
        data,
        limits.max_archive_size,
    )
}

fn append_record(
    output: &mut Vec<u8>,
    inode: u32,
    mode: u32,
    nlink: u32,
    name: &[u8],
    data: &[u8],
    max_size: usize,
) -> Result<(), InitramfsError> {
    let name_size = name
        .len()
        .checked_add(1)
        .ok_or(InitramfsError::LimitExceeded)?;
    let fields = [
        inode,
        mode,
        0,
        0,
        nlink,
        0,
        u32::try_from(data.len()).map_err(|_| InitramfsError::LimitExceeded)?,
        0,
        0,
        0,
        0,
        u32::try_from(name_size).map_err(|_| InitramfsError::LimitExceeded)?,
        0,
    ];
    let record_size = NEWC_HEADER_LEN
        .checked_add(name_size)
        .and_then(|size| align_up(size, 4))
        .and_then(|size| size.checked_add(data.len()))
        .and_then(|size| align_up(size, 4))
        .ok_or(InitramfsError::LimitExceeded)?;
    if output
        .len()
        .checked_add(record_size)
        .is_none_or(|size| size > max_size)
    {
        return Err(InitramfsError::LimitExceeded);
    }

    output.extend_from_slice(NEWC_MAGIC);
    for field in fields {
        write!(output, "{field:08x}").expect("writing to Vec cannot fail");
    }
    output.extend_from_slice(name);
    output.push(0);
    pad_to(output, 4);
    output.extend_from_slice(data);
    pad_to(output, 4);
    Ok(())
}

fn align_up(value: usize, alignment: usize) -> Option<usize> {
    value
        .checked_add(alignment - 1)
        .map(|sum| sum / alignment * alignment)
}

fn pad_to(output: &mut Vec<u8>, alignment: usize) {
    output.resize(
        align_up(output.len(), alignment).expect("small alignment"),
        0,
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishResult {
    Published,
}

/// Publish a completed cache artifact with a same-directory atomic rename.
///
/// The temporary file is removed on every pre-rename failure. This file-level
/// helper permits atomic replacement; published maintenance artifact directories
/// use a separate no-removal publication path under a per-key lock.
pub fn publish_atomic(path: &Path, contents: &[u8]) -> io::Result<PublishResult> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    crate::atomic_file::ensure_private_dir(parent)?;
    let temp = temporary_path(path);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(parent)?
            .sync_all()?;
        Ok(PublishResult::Published)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn temporary_path(path: &Path) -> PathBuf {
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.tmp-{}-{sequence}", std::process::id()))
}

pub const MAINTENANCE_BUILDER_FORMAT_VERSION: u32 = 8;
pub const KERNEL_RELEASE: &str = "6.12.100+deb13-arm64";
const KERNEL_URL: &str = "https://security.debian.org/debian-security/pool/updates/main/l/linux-signed-arm64/linux-image-6.12.100+deb13-arm64_6.12.100-1_arm64.deb";
const KERNEL_SIZE: u64 = 92_764_500;
const KERNEL_SHA256: &str = "b705c9741cfd29e160da0909cd4e2eb5c118136af1418d4ffcb90a47c52bb5ea";
const BUSYBOX_URL: &str =
    "https://deb.debian.org/debian/pool/main/b/busybox/busybox-static_1.37.0-6+b8_arm64.deb";
const BUSYBOX_SIZE: u64 = 847_136;
const BUSYBOX_SHA256: &str = "6d144e5012d47ec3a6f2102ba6fac644ad34c989373fed30c1bb7264f5cd3616";
const TAR_LIST_LIMIT: u64 = 32 * 1024 * 1024;
const TAR_METADATA_LIMIT: u64 = 64 * 1024;
const MODULE_FILE_LIMIT: u64 = 256 * 1024 * 1024;
const MODULE_TOTAL_LIMIT: usize = 700 * 1024 * 1024;
const MODULE_TAR_STREAM_LIMIT: u64 = 1024 * 1024 * 1024;
const MODULE_ENTRY_LIMIT: usize = 65_000;

#[derive(Clone, Debug)]
pub struct MaintenanceArtifacts {
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
    pub cache_key: String,
}

#[derive(Clone, Copy)]
struct PackageSpec {
    name: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
}

impl PackageSpec {
    fn digest(self) -> io::Result<[u8; 32]> {
        if self.sha256.len() != 64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid built-in digest",
            ));
        }
        let mut digest = [0_u8; 32];
        for (index, pair) in self.sha256.as_bytes().chunks_exact(2).enumerate() {
            digest[index] = (hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?;
        }
        Ok(digest)
    }

    fn pinned(self) -> io::Result<PinnedInput> {
        Ok(PinnedInput {
            name: self.name,
            url: self.url,
            size: self.size,
            sha256: self.digest()?,
        })
    }
}

pub struct MaintenanceBuilder {
    pub cache_dir: PathBuf,
}

impl MaintenanceBuilder {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { cache_dir }
    }

    pub fn ensure(&self) -> io::Result<MaintenanceArtifacts> {
        let kernel = PackageSpec {
            name: "debian-arm64-kernel",
            url: KERNEL_URL,
            size: KERNEL_SIZE,
            sha256: KERNEL_SHA256,
        };
        let busybox = PackageSpec {
            name: "debian-arm64-busybox",
            url: BUSYBOX_URL,
            size: BUSYBOX_SIZE,
            sha256: BUSYBOX_SHA256,
        };
        let inputs: &'static [PinnedInput] =
            Box::leak(vec![kernel.pinned()?, busybox.pinned()?].into_boxed_slice());
        let manifest = PinnedInputManifest {
            builder_format_version: MAINTENANCE_BUILDER_FORMAT_VERSION,
            inputs,
        };
        let cache_key = manifest.cache_key()?;
        let output = self.cache_dir.join(&cache_key);
        let artifacts = MaintenanceArtifacts {
            kernel: output.join("kernel"),
            initramfs: output.join("initramfs"),
            cache_key: cache_key.clone(),
        };
        if artifacts.kernel.is_file() && artifacts.initramfs.is_file() {
            return Ok(artifacts);
        }
        crate::atomic_file::ensure_private_dir(&self.cache_dir)?;
        let _cache_key_lock = crate::project::ProjectLock::acquire(
            &self.cache_dir.join(format!(".{cache_key}.lock")),
        )?;
        if artifacts.kernel.is_file() && artifacts.initramfs.is_file() {
            return Ok(artifacts);
        }
        if output.exists() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "maintenance cache artifact is incomplete; refusing to replace a published directory",
            ));
        }
        let downloads = self.cache_dir.join("downloads");
        crate::atomic_file::ensure_private_dir(&downloads)?;
        let kernel_package = self.ensure_download(kernel, &downloads)?;
        let busybox_package = self.ensure_download(busybox, &downloads)?;
        let temporary = self.cache_dir.join(format!(
            ".maintenance.tmp-{}-{}",
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        if temporary.exists() {
            fs::remove_dir_all(&temporary)?;
        }
        fs::create_dir(&temporary)?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o700))?;
        let result = self.build(&kernel_package, &busybox_package, &temporary);
        match result {
            Ok(()) => {
                publish_artifact_directory(&temporary, &output)?;
                Ok(artifacts)
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&temporary);
                Err(error)
            }
        }
    }

    fn ensure_download(&self, spec: PackageSpec, downloads: &Path) -> io::Result<PathBuf> {
        let filename = spec.url.rsplit('/').next().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "package URL has no filename")
        })?;
        let path = downloads.join(filename);
        let pinned = spec.pinned()?;
        if verify_existing_download(&path, &pinned, &SystemHostTools)? {
            return Ok(path);
        }
        let temporary = downloads.join(format!(".{filename}.tmp-{}", std::process::id()));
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
            .arg(spec.url)
            .status()?;
        if !status.success() {
            let _ = fs::remove_file(&temporary);
            return Err(io::Error::other(format!(
                "download failed for {}",
                spec.name
            )));
        }
        spec.pinned()?.open_verified(&temporary, &SystemHostTools)?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &path)?;
        Ok(path)
    }

    fn build(&self, kernel_deb: &Path, busybox_deb: &Path, output: &Path) -> io::Result<()> {
        let kernel_tar = extract_deb_data(kernel_deb, output, "kernel-data")?;
        let busybox_tar = extract_deb_data(busybox_deb, output, "busybox-data")?;
        let kernel_members = validate_tar_names(&kernel_tar)?;
        validate_tar_names(&busybox_tar)?;
        let kernel_path = format!("./boot/vmlinuz-{KERNEL_RELEASE}");
        let kernel_path_without_dot = format!("boot/vmlinuz-{KERNEL_RELEASE}");
        let kernel_bytes = tar_extract_file_any(
            &kernel_tar,
            &[&kernel_path, &kernel_path_without_dot],
            256 * 1024 * 1024,
        )?;
        crate::atomic_file::atomic_write(&output.join("kernel"), &kernel_bytes, 0o600)?;
        let busybox_bytes = tar_extract_file_any(
            &busybox_tar,
            &[
                "./bin/busybox",
                "bin/busybox",
                "./usr/bin/busybox",
                "usr/bin/busybox",
            ],
            16 * 1024 * 1024,
        )?;
        let mut entries = vec![
            InitramfsEntry::directory("bin", 0o755),
            InitramfsEntry::directory("proc", 0o755),
            InitramfsEntry::directory("sys", 0o755),
            InitramfsEntry::directory("dev", 0o755),
            InitramfsEntry::directory("control", 0o755),
            InitramfsEntry::directory("status", 0o755),
            InitramfsEntry::directory("target", 0o755),
            InitramfsEntry::file("bin/busybox", 0o755, busybox_bytes),
            InitramfsEntry::directory("lib", 0o755),
            InitramfsEntry::directory("lib/modules", 0o755),
            InitramfsEntry::directory(format!("lib/modules/{KERNEL_RELEASE}"), 0o755),
            InitramfsEntry::file(
                "init",
                0o755,
                crate::guest_contract::maintenance_init()
                    .as_bytes()
                    .to_vec(),
            ),
        ];
        for applet in [
            "sh",
            "mount",
            "mountpoint",
            "mkdir",
            "cp",
            "chmod",
            "ln",
            "mv",
            "sync",
            "umount",
            "poweroff",
            "modprobe",
            "blkid",
        ] {
            entries.push(InitramfsEntry::symlink(format!("bin/{applet}"), "busybox"));
        }
        let mut module_entries = read_safe_module_entries(&kernel_tar, &kernel_members)?;
        ensure_maintenance_module_metadata(&mut module_entries)?;
        entries.extend(module_entries);
        let initramfs = build_newc(
            entries,
            InitramfsLimits {
                max_entries: 65_536,
                max_file_size: 256 * 1024 * 1024,
                max_archive_size: 768 * 1024 * 1024,
            },
        )
        .map_err(io::Error::other)?;
        crate::atomic_file::atomic_write(&output.join("initramfs"), &initramfs, 0o600)?;
        fs::remove_file(kernel_tar)?;
        fs::remove_file(busybox_tar)?;
        Ok(())
    }
}

fn verify_existing_download(
    path: &Path,
    pinned: &PinnedInput,
    tools: &impl HostToolBoundary,
) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => pinned
            .open_verified(path, tools)
            .map(|_| true)
            .map_err(|error| corrupted_download_error(path, pinned.name, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn corrupted_download_error(path: &Path, name: &str, error: io::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "existing pinned maintenance download for {name} is invalid ({error}); Viber did not modify it. Move or remove {} explicitly before retrying",
            path.display()
        ),
    )
}

fn publish_artifact_directory(temporary: &Path, output: &Path) -> io::Result<()> {
    match fs::rename(temporary, output) {
        Ok(()) => Ok(()),
        Err(_error) if output.is_dir() => {
            let _ = fs::remove_dir_all(temporary);
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "maintenance artifact was already published",
            ))
        }
        Err(error) => Err(error),
    }
}

fn extract_deb_data(deb: &Path, output: &Path, name: &str) -> io::Result<PathBuf> {
    let bytes = crate::atomic_file::read_bounded_regular(deb, 1024 * 1024 * 1024)?;
    let members = parse_debian_ar(&bytes, ArchiveLimits::default()).map_err(io::Error::other)?;
    if members.len() != 3
        || members[0].name != "debian-binary"
        || members[0].data != b"2.0\n"
        || members[1].name != "control.tar.xz" && members[1].name != "control.tar.zst"
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected Debian package members",
        ));
    }
    let data = &members[2];
    if !matches!(data.name, "data.tar.xz" | "data.tar.zst" | "data.tar.gz") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected Debian data member",
        ));
    }
    let extension = data.name.strip_prefix("data.tar.").unwrap();
    let path = output.join(format!("{name}.tar.{extension}"));
    crate::atomic_file::atomic_write(&path, data.data, 0o600)?;
    Ok(path)
}

fn validate_tar_names(path: &Path) -> io::Result<Vec<String>> {
    let mut child = Command::new("/usr/bin/tar")
        .arg("-tf")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(TAR_LIST_LIMIT + 1)
        .read_to_end(&mut output)?;
    let status = child.wait()?;
    if !status.success() || output.len() as u64 > TAR_LIST_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tar listing failed or exceeded limit",
        ));
    }
    let text = std::str::from_utf8(&output)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "tar listing is not UTF-8"))?;
    let mut names = Vec::new();
    let mut normalized_names = HashSet::new();
    for raw in text.lines() {
        if names.len() >= 100_000 || raw.len() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tar listing exceeds bounds",
            ));
        }
        let name = normalize_tar_name(raw);
        if name.is_empty() {
            continue;
        }
        validate_relative_name(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "unsafe tar path"))?;
        if !normalized_names.insert(name.to_owned()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate tar member",
            ));
        }
        names.push(raw.to_owned());
    }
    Ok(names)
}

fn tar_extract_file_any(tar: &Path, candidates: &[&str], maximum: u64) -> io::Result<Vec<u8>> {
    let names = validate_tar_names(tar)?;
    let candidate = candidates
        .iter()
        .find(|candidate| names.iter().any(|name| name == **candidate))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "declared package file missing"))?;
    tar_extract_file(tar, candidate, maximum)
}

fn tar_extract_file(tar: &Path, member: &str, maximum: u64) -> io::Result<Vec<u8>> {
    let names = validate_tar_names(tar)?;
    if !names.iter().any(|name| name == member) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("declared package file missing: {member}"),
        ));
    }
    if tar_member_type(tar, member)? != b'-' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "declared package file is not a regular archive member",
        ));
    }
    tar_extract_bounded(tar, member, maximum)
}

fn tar_extract_bounded(tar: &Path, member: &str, maximum: u64) -> io::Result<Vec<u8>> {
    let mut child = Command::new("/usr/bin/tar")
        .arg("-xOf")
        .arg(tar)
        .arg("--")
        .arg(member)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(maximum + 1)
        .read_to_end(&mut output)?;
    let status = child.wait()?;
    if !status.success() || output.len() as u64 > maximum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "extracted file exceeds bound",
        ));
    }
    Ok(output)
}

fn normalize_tar_name(raw: &str) -> &str {
    raw.strip_prefix("./").unwrap_or(raw).trim_end_matches('/')
}

fn tar_member_type(tar: &Path, member: &str) -> io::Result<u8> {
    let mut child = Command::new("/usr/bin/tar")
        .arg("--no-recursion")
        .arg("-tvf")
        .arg(tar)
        .arg("--")
        .arg(member)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(TAR_METADATA_LIMIT + 1)
        .read_to_end(&mut output)?;
    let status = child.wait()?;
    if !status.success() || output.is_empty() || output.len() as u64 > TAR_METADATA_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tar member metadata failed or exceeded limit",
        ));
    }
    Ok(output[0])
}

fn validate_safe_module_kind(kind: u8, expanded_size: usize, total: usize) -> io::Result<()> {
    if kind != b'-' && kind != b'd' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel module archive contains a link or special member",
        ));
    }
    if expanded_size > MODULE_FILE_LIMIT as usize
        || total
            .checked_add(expanded_size)
            .is_none_or(|size| size > MODULE_TOTAL_LIMIT)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel module archive exceeds expanded-size bounds",
        ));
    }
    Ok(())
}

fn select_module_paths(names: &[String]) -> io::Result<Vec<(&str, String)>> {
    let module_root = format!("lib/modules/{KERNEL_RELEASE}");
    let source_prefixes = [format!("{module_root}/"), format!("usr/{module_root}/")];
    let selected: Vec<_> = names
        .iter()
        .filter_map(|raw| {
            let normalized = normalize_tar_name(raw);
            source_prefixes.iter().find_map(|prefix| {
                normalized
                    .strip_prefix(prefix)
                    .map(|relative| (raw.as_str(), format!("{module_root}/{relative}")))
            })
        })
        .collect();
    if selected.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "kernel module tree is missing",
        ));
    }
    if selected.len() > MODULE_ENTRY_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel module archive exceeds entry bound",
        ));
    }
    let mut canonical_paths = HashSet::with_capacity(selected.len());
    if selected
        .iter()
        .any(|(_, path)| !canonical_paths.insert(path.as_str()))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "duplicate canonical module entry",
        ));
    }
    Ok(selected)
}

fn read_safe_module_entries(tar: &Path, names: &[String]) -> io::Result<Vec<InitramfsEntry>> {
    match tar.extension().and_then(|extension| extension.to_str()) {
        // The pinned kernel package is XZ-compressed. Decode and parse it once;
        // per-member `/usr/bin/tar` calls repeatedly decompress the entire archive.
        Some("xz") => read_safe_module_entries_from_reader(
            lzma_rust2::XzReader::new(File::open(tar)?, true),
            names,
        ),
        Some("tar") => read_safe_module_entries_from_reader(File::open(tar)?, names),
        _ => read_safe_module_entries_with_tar_commands(tar, names),
    }
}

fn read_safe_module_entries_from_reader(
    reader: impl Read,
    names: &[String],
) -> io::Result<Vec<InitramfsEntry>> {
    read_safe_module_entries_from_reader_with_limit(reader, names, MODULE_TAR_STREAM_LIMIT)
}

fn read_safe_module_entries_from_reader_with_limit(
    reader: impl Read,
    names: &[String],
    stream_limit: u64,
) -> io::Result<Vec<InitramfsEntry>> {
    let selected = select_module_paths(names)?;
    let mut selected_by_source = HashMap::with_capacity(selected.len());
    for (raw, canonical) in selected {
        selected_by_source.insert(normalize_tar_name(raw).to_owned(), canonical);
    }

    let mut total = 0_usize;
    let mut entries = Vec::with_capacity(selected_by_source.len());
    let mut archive = tar::Archive::new(reader.take(stream_limit.saturating_add(1)));
    let archived_entries = archive
        .entries()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    for archived in archived_entries {
        let mut archived =
            archived.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let source = String::from_utf8(archived.path_bytes().into_owned())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "tar path is not UTF-8"))?;
        let Some(path) = selected_by_source.remove(normalize_tar_name(&source)) else {
            continue;
        };
        let kind = archived.header().entry_type();
        if kind.is_dir() {
            validate_safe_module_kind(b'd', 0, total)?;
            entries.push(InitramfsEntry::directory(path, 0o755));
            continue;
        }
        if !kind.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kernel module archive contains a link or special member",
            ));
        }
        let declared_size = usize::try_from(archived.size()).unwrap_or(usize::MAX);
        validate_safe_module_kind(b'-', declared_size, total)?;
        let mut data = Vec::with_capacity(declared_size);
        archived
            .by_ref()
            .take(MODULE_FILE_LIMIT + 1)
            .read_to_end(&mut data)?;
        validate_safe_module_kind(b'-', data.len(), total)?;
        total += data.len();
        entries.push(InitramfsEntry::file(path, 0o644, data));
    }
    let mut remainder = archive.into_inner();
    io::copy(&mut remainder, &mut io::sink())?;
    if remainder.limit() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel module tar exceeds expanded stream bound",
        ));
    }
    if !selected_by_source.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "declared kernel module member is missing from data tar",
        ));
    }
    Ok(entries)
}

fn read_safe_module_entries_with_tar_commands(
    tar: &Path,
    names: &[String],
) -> io::Result<Vec<InitramfsEntry>> {
    let selected = select_module_paths(names)?;
    let mut total = 0_usize;
    let mut entries = Vec::with_capacity(selected.len());
    for (raw, path) in selected {
        let kind = tar_member_type(tar, raw)?;
        validate_safe_module_kind(kind, 0, total)?;
        if kind == b'd' {
            entries.push(InitramfsEntry::directory(path, 0o755));
            continue;
        }
        // No archive path is ever given to a filesystem extractor. Each declared
        // regular member is streamed through a hard cap and then encoded directly.
        let data = tar_extract_bounded(tar, raw, MODULE_FILE_LIMIT)?;
        validate_safe_module_kind(kind, data.len(), total)?;
        total += data.len();
        entries.push(InitramfsEntry::file(path, 0o644, data));
    }
    Ok(entries)
}

fn ensure_maintenance_module_metadata(entries: &mut Vec<InitramfsEntry>) -> io::Result<()> {
    let module_root = format!("lib/modules/{KERNEL_RELEASE}");
    let metadata_path = format!("{module_root}/modules.dep");
    if let Some(metadata) = entries.iter().find(|entry| entry.path == metadata_path) {
        return if matches!(&metadata.kind, InitramfsEntryKind::File(_)) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kernel modules.dep is not a regular file",
            ))
        };
    }

    // Debian generates modules.dep in the package post-install hook, so the raw
    // kernel .deb does not contain it. The Maintenance VM needs only these pinned
    // modules; synthesize their exact dependency graph without running host depmod.
    let file_paths: HashSet<_> = entries
        .iter()
        .filter_map(|entry| match entry.kind {
            InitramfsEntryKind::File(_) => Some(entry.path.as_str()),
            _ => None,
        })
        .collect();
    let find_module = |relative: &str| {
        [".ko", ".ko.xz", ".ko.gz", ".ko.zst"]
            .into_iter()
            .find_map(|suffix| {
                let candidate = format!("{module_root}/kernel/{relative}{suffix}");
                file_paths.get(candidate.as_str()).copied()
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("required maintenance module is missing: {relative}"),
                )
            })
    };
    let virtio_blk = find_module("drivers/block/virtio_blk")?;
    let crc32c_generic = find_module("crypto/crc32c_generic")?;
    let jbd2 = find_module("fs/jbd2/jbd2")?;
    let mbcache = find_module("fs/mbcache")?;
    let crc16 = find_module("lib/crc16")?;
    let ext4 = find_module("fs/ext4/ext4")?;
    let kernel_prefix = format!("{module_root}/");
    let relative = |path: &str| {
        path.strip_prefix(&kernel_prefix)
            .expect("selected module is below module root")
            .to_owned()
    };
    let virtio_blk = relative(virtio_blk);
    let crc32c_generic = relative(crc32c_generic);
    let jbd2 = relative(jbd2);
    let mbcache = relative(mbcache);
    let crc16 = relative(crc16);
    let ext4 = relative(ext4);
    // BusyBox modprobe discovers unresolved dependencies while scanning this file
    // once, so each dependency's own record must follow its dependent's record.
    // Ext4 requests crc32c through the crypto API at mount time, so that module is
    // required even though it is absent from ext4's static `depends` metadata.
    let metadata = format!(
        "{ext4}: {jbd2} {mbcache} {crc16}\n{jbd2}:\n{mbcache}:\n{crc16}:\n{crc32c_generic}:\n{virtio_blk}:\n"
    );
    entries.push(InitramfsEntry::file(
        metadata_path,
        0o644,
        metadata.into_bytes(),
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn ar_member(name: &str, mode: &str, data: &[u8]) -> Vec<u8> {
        let header = format!(
            "{name:<16}{:<12}{:<6}{:<6}{mode:<8}{:<10}`\n",
            0,
            0,
            0,
            data.len()
        );
        assert_eq!(header.len(), 60);
        let mut result = header.into_bytes();
        result.extend_from_slice(data);
        if !data.len().is_multiple_of(2) {
            result.push(b'\n');
        }
        result
    }

    fn archive(members: &[Vec<u8>]) -> Vec<u8> {
        let mut result = b"!<arch>\n".to_vec();
        for member in members {
            result.extend_from_slice(member);
        }
        result
    }

    fn module_tar_fixture(label: &str, files: &[(&str, &[u8])]) -> (PathBuf, PathBuf) {
        let root = test_path(label);
        for (path, data) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        let tar = root.with_extension("tar.xz");
        let status = Command::new("/usr/bin/tar")
            .arg("-cJf")
            .arg(&tar)
            .arg("-C")
            .arg(&root)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());
        (root, tar)
    }

    #[test]
    fn usrmerged_module_tree_maps_to_runtime_module_path() {
        let source =
            format!("usr/lib/modules/{KERNEL_RELEASE}/kernel/drivers/virtio/virtio_blk.ko");
        let expected = format!("lib/modules/{KERNEL_RELEASE}/kernel/drivers/virtio/virtio_blk.ko");
        let (root, tar) = module_tar_fixture("usrmerged-modules", &[(&source, b"module data")]);

        let names = validate_tar_names(&tar).unwrap();
        let entries = read_safe_module_entries(&tar, &names).unwrap();
        let module = entries
            .iter()
            .find(|entry| entry.path == expected)
            .expect("canonical module entry");
        assert_eq!(
            module.kind,
            InitramfsEntryKind::File(b"module data".to_vec())
        );
        assert!(entries.iter().all(|entry| !entry.path.starts_with("usr/")));

        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
    }

    #[test]
    fn module_entries_can_be_constructed_from_one_archive_stream() {
        let source = format!("usr/lib/modules/{KERNEL_RELEASE}/modules.dep");
        let expected = format!("lib/modules/{KERNEL_RELEASE}/modules.dep");
        let (root, tar) =
            module_tar_fixture("single-pass-modules", &[(&source, b"kernel/a.ko:\n")]);
        let names = validate_tar_names(&tar).unwrap();

        let entries = read_safe_module_entries_from_reader(
            lzma_rust2::XzReader::new(fs::File::open(&tar).unwrap(), true),
            &names,
        )
        .unwrap();

        assert!(entries.iter().any(|entry| {
            entry.path == expected
                && entry.kind == InitramfsEntryKind::File(b"kernel/a.ko:\n".to_vec())
        }));
        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
    }

    #[test]
    fn missing_package_module_dependencies_are_synthesized_for_maintenance() {
        let root = format!("lib/modules/{KERNEL_RELEASE}/kernel");
        let mut entries = vec![
            InitramfsEntry::file(
                format!("{root}/drivers/block/virtio_blk.ko.xz"),
                0o644,
                vec![],
            ),
            InitramfsEntry::file(format!("{root}/fs/ext4/ext4.ko.xz"), 0o644, vec![]),
            InitramfsEntry::file(format!("{root}/crypto/crc32c_generic.ko.xz"), 0o644, vec![]),
            InitramfsEntry::file(format!("{root}/fs/jbd2/jbd2.ko.xz"), 0o644, vec![]),
            InitramfsEntry::file(format!("{root}/fs/mbcache.ko.xz"), 0o644, vec![]),
            InitramfsEntry::file(format!("{root}/lib/crc16.ko.xz"), 0o644, vec![]),
        ];

        ensure_maintenance_module_metadata(&mut entries).unwrap();

        let metadata_path = format!("lib/modules/{KERNEL_RELEASE}/modules.dep");
        let metadata = entries
            .iter()
            .find(|entry| entry.path == metadata_path)
            .expect("synthesized modules.dep");
        let InitramfsEntryKind::File(data) = &metadata.kind else {
            panic!("modules.dep must be a regular file");
        };
        let metadata = std::str::from_utf8(data).unwrap();
        assert!(metadata.contains("kernel/drivers/block/virtio_blk.ko.xz:"));
        assert!(metadata.contains("kernel/crypto/crc32c_generic.ko.xz:"));
        let ext4 = "kernel/fs/ext4/ext4.ko.xz: kernel/fs/jbd2/jbd2.ko.xz kernel/fs/mbcache.ko.xz kernel/lib/crc16.ko.xz";
        assert!(metadata.contains(ext4));
        let ext4_offset = metadata.find(ext4).unwrap();
        for dependency in [
            "kernel/fs/jbd2/jbd2.ko.xz:",
            "kernel/fs/mbcache.ko.xz:",
            "kernel/lib/crc16.ko.xz:",
        ] {
            assert!(
                ext4_offset < metadata.find(dependency).unwrap(),
                "BusyBox's one-pass modules.dep parser requires dependency records after their dependent"
            );
        }
    }

    #[test]
    fn large_usrmerged_module_directory_maps_only_the_selected_member() {
        let root = test_path("large-usrmerged-module-directory");
        let module_directory = format!("usr/lib/modules/{KERNEL_RELEASE}/kernel");
        let source = root.join(&module_directory);
        fs::create_dir_all(&source).unwrap();
        for index in 0..1_000 {
            fs::write(source.join(format!("module-{index:04}.ko")), []).unwrap();
        }
        let tar = root.with_extension("tar");
        assert!(
            Command::new("/usr/bin/tar")
                .arg("-cf")
                .arg(&tar)
                .arg("-C")
                .arg(&root)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );
        let names = validate_tar_names(&tar).unwrap();
        let directory = names
            .into_iter()
            .find(|name| normalize_tar_name(name) == module_directory)
            .unwrap();

        let result = read_safe_module_entries(&tar, &[directory]);

        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
        assert_eq!(
            result.unwrap(),
            [InitramfsEntry::directory(
                format!("lib/modules/{KERNEL_RELEASE}/kernel"),
                0o755,
            )]
        );
    }

    #[test]
    fn single_pass_module_reader_bounds_the_expanded_tar_stream() {
        let source = format!("usr/lib/modules/{KERNEL_RELEASE}/modules.dep");
        let padding = vec![0_u8; 8 * 1024];
        let (root, tar) = module_tar_fixture(
            "expanded-tar-limit",
            &[
                (&source, b"kernel/a.ko:\n"),
                ("unrelated-padding", &padding),
            ],
        );
        let names = validate_tar_names(&tar).unwrap();

        let result = read_safe_module_entries_from_reader_with_limit(
            lzma_rust2::XzReader::new(fs::File::open(&tar).unwrap(), true),
            &names,
            1024,
        );

        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn single_pass_module_reader_validates_the_xz_footer() {
        let source = format!("usr/lib/modules/{KERNEL_RELEASE}/modules.dep");
        let (root, tar) = module_tar_fixture("corrupt-xz-footer", &[(&source, b"kernel/a.ko:\n")]);
        let names = validate_tar_names(&tar).unwrap();
        let mut compressed = fs::read(&tar).unwrap();
        *compressed.last_mut().unwrap() ^= 0xff;

        let result = read_safe_module_entries_from_reader(
            lzma_rust2::XzReader::new(io::Cursor::new(compressed), true),
            &names,
        );

        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn single_pass_module_reader_rejects_links() {
        let root = test_path("linked-usrmerged-module");
        let source = root.join(format!("usr/lib/modules/{KERNEL_RELEASE}/modules.dep"));
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("target", &source).unwrap();
        let tar = root.with_extension("tar.xz");
        assert!(
            Command::new("/usr/bin/tar")
                .arg("-cJf")
                .arg(&tar)
                .arg("-C")
                .arg(&root)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );
        let names = validate_tar_names(&tar).unwrap();

        let result = read_safe_module_entries(&tar, &names);

        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("link or special member"));
    }

    #[test]
    fn crc32c_loading_uses_the_eighth_builder_format() {
        assert_eq!(MAINTENANCE_BUILDER_FORMAT_VERSION, 8);
    }

    #[test]
    #[ignore = "downloads and expands the exact pinned Debian packages"]
    fn exact_pinned_packages_build_maintenance_artifacts() {
        let cache = test_path("pinned-maintenance-build");

        let artifacts = MaintenanceBuilder::new(cache.clone()).ensure().unwrap();

        assert!(fs::metadata(&artifacts.kernel).unwrap().len() > 0);
        assert!(fs::metadata(&artifacts.initramfs).unwrap().len() > 0);
        assert!(artifacts.cache_key.starts_with("maintenance-v8-"));
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn module_sources_cannot_collide_at_the_canonical_runtime_path() {
        let relative = "kernel/drivers/virtio/virtio_blk.ko";
        let legacy = format!("lib/modules/{KERNEL_RELEASE}/{relative}");
        let usrmerged = format!("usr/lib/modules/{KERNEL_RELEASE}/{relative}");
        let (root, tar) = module_tar_fixture(
            "colliding-modules",
            &[(&legacy, b"legacy"), (&usrmerged, b"usrmerged")],
        );

        let names = validate_tar_names(&tar).unwrap();
        let result = read_safe_module_entries(&tar, &names);

        fs::remove_dir_all(root).unwrap();
        fs::remove_file(tar).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error
                .to_string()
                .contains("duplicate canonical module entry")
        );
    }

    #[test]
    fn module_source_entry_limit_is_enforced_before_archive_reads() {
        let names = (0..=MODULE_ENTRY_LIMIT)
            .map(|index| format!("usr/lib/modules/{KERNEL_RELEASE}/module-{index}.ko"))
            .collect::<Vec<_>>();

        let error = read_safe_module_entries(Path::new("archive-is-not-read"), &names).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeds entry bound"));
    }

    #[test]
    fn newc_is_deterministic_regardless_of_input_order() {
        let a = InitramfsEntry::file("init", 0o755, b"#!/bin/sh\n".to_vec());
        let b = InitramfsEntry::directory("bin", 0o755);
        let c = InitramfsEntry::symlink("bin/sh", "../init");
        let first = build_newc(
            vec![a.clone(), b.clone(), c.clone()],
            InitramfsLimits::default(),
        )
        .unwrap();
        let second = build_newc(vec![c, a, b], InitramfsLimits::default()).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn newc_records_are_aligned_and_end_in_a_padded_trailer() {
        let bytes = build_newc(
            vec![InitramfsEntry::file("odd", 0o600, vec![1, 2, 3])],
            InitramfsLimits::default(),
        )
        .unwrap();
        assert_eq!(bytes.len() % 512, 0);
        let mut cursor = 0;
        let mut names = Vec::new();
        loop {
            assert_eq!(cursor % 4, 0);
            assert_eq!(&bytes[cursor..cursor + 6], NEWC_MAGIC);
            let field = |offset: usize| {
                usize::from_str_radix(
                    std::str::from_utf8(&bytes[cursor + offset..cursor + offset + 8]).unwrap(),
                    16,
                )
                .unwrap()
            };
            let file_size = field(54);
            let name_size = field(94);
            let name_start = cursor + NEWC_HEADER_LEN;
            let name = std::str::from_utf8(&bytes[name_start..name_start + name_size - 1]).unwrap();
            names.push(name.to_owned());
            cursor = align_up(name_start + name_size, 4).unwrap();
            cursor = align_up(cursor + file_size, 4).unwrap();
            if name == TRAILER {
                break;
            }
        }
        assert_eq!(names, ["odd", TRAILER]);
        assert!(bytes[cursor..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn newc_rejects_traversal_unsafe_links_duplicates_and_bounds() {
        assert_eq!(
            build_newc(
                vec![InitramfsEntry::file("../init", 0o755, vec![])],
                InitramfsLimits::default()
            ),
            Err(InitramfsError::UnsafePath)
        );
        assert_eq!(
            build_newc(
                vec![InitramfsEntry::file("/init", 0o755, vec![])],
                InitramfsLimits::default()
            ),
            Err(InitramfsError::UnsafePath)
        );
        assert_eq!(
            build_newc(
                vec![InitramfsEntry::symlink("bin/sh", "../../escape")],
                InitramfsLimits::default()
            ),
            Err(InitramfsError::UnsafeLink)
        );
        assert_eq!(
            build_newc(
                vec![
                    InitramfsEntry::directory("bin", 0o755),
                    InitramfsEntry::directory("bin", 0o755)
                ],
                InitramfsLimits::default()
            ),
            Err(InitramfsError::DuplicateEntry)
        );
        let limits = InitramfsLimits {
            max_entries: 1,
            ..InitramfsLimits::default()
        };
        assert_eq!(
            build_newc(
                vec![
                    InitramfsEntry::directory("a", 0o755),
                    InitramfsEntry::directory("b", 0o755)
                ],
                limits
            ),
            Err(InitramfsError::LimitExceeded)
        );
    }

    #[test]
    fn ar_accepts_regular_debian_members_and_rejects_truncation() {
        let bytes = archive(&[
            ar_member("debian-binary/", "100644", b"2.0\n"),
            ar_member("data.tar.xz/", "100644", b"xz"),
        ]);
        let parsed = parse_debian_ar(&bytes, ArchiveLimits::default()).unwrap();
        assert_eq!(
            parsed[0],
            ArMember {
                name: "debian-binary",
                data: b"2.0\n"
            }
        );
        assert_eq!(parsed[1].name, "data.tar.xz");
        assert_eq!(
            parse_debian_ar(&bytes[..bytes.len() - 1], ArchiveLimits::default()),
            Err(ArchiveError::Truncated)
        );
    }

    #[test]
    fn ar_rejects_malformed_traversal_duplicates_special_files_and_bounds() {
        let mut malformed = archive(&[ar_member("ok/", "100644", b"")]);
        malformed[8 + 58] = b'x';
        assert_eq!(
            parse_debian_ar(&malformed, ArchiveLimits::default()),
            Err(ArchiveError::MalformedHeader)
        );
        assert_eq!(
            parse_debian_ar(
                &archive(&[ar_member("../bad/", "100644", b"")]),
                ArchiveLimits::default()
            ),
            Err(ArchiveError::UnsafeName)
        );
        assert_eq!(
            parse_debian_ar(
                &archive(&[ar_member("/absolute/", "100644", b"")]),
                ArchiveLimits::default()
            ),
            Err(ArchiveError::UnsafeName)
        );
        assert_eq!(
            parse_debian_ar(
                &archive(&[
                    ar_member("same/", "100644", b"a"),
                    ar_member("same/", "100644", b"b")
                ]),
                ArchiveLimits::default()
            ),
            Err(ArchiveError::DuplicateMember)
        );
        assert_eq!(
            parse_debian_ar(
                &archive(&[ar_member("device/", "020666", b"")]),
                ArchiveLimits::default()
            ),
            Err(ArchiveError::SpecialFile)
        );
        let limits = ArchiveLimits {
            max_members: 1,
            ..ArchiveLimits::default()
        };
        assert_eq!(
            parse_debian_ar(
                &archive(&[
                    ar_member("a/", "100644", b""),
                    ar_member("b/", "100644", b"")
                ]),
                limits
            ),
            Err(ArchiveError::LimitExceeded)
        );
        let limits = ArchiveLimits {
            max_member_size: 1,
            ..ArchiveLimits::default()
        };
        assert_eq!(
            parse_debian_ar(&archive(&[ar_member("large/", "100644", b"xx")]), limits),
            Err(ArchiveError::LimitExceeded)
        );
    }

    struct FixedDigest([u8; 32]);
    impl HostToolBoundary for FixedDigest {
        fn sha256(&self, _file: &File) -> io::Result<[u8; 32]> {
            Ok(self.0)
        }
    }

    #[test]
    fn module_archive_policy_rejects_links_special_types_and_expanded_oversize() {
        for hostile in [b'l', b'h', b'c', b'b', b'p'] {
            assert!(validate_safe_module_kind(hostile, 0, 0).is_err());
        }
        assert!(validate_safe_module_kind(b'-', MODULE_FILE_LIMIT as usize + 1, 0).is_err());
        assert!(validate_safe_module_kind(b'-', 1, MODULE_TOTAL_LIMIT).is_err());
        assert!(validate_safe_module_kind(b'-', 1, 0).is_ok());
        assert!(validate_safe_module_kind(b'd', 0, 0).is_ok());
    }

    #[test]
    fn existing_corrupt_download_is_left_untouched_with_actionable_error() {
        let path = test_path("corrupt-download");
        fs::write(&path, b"data").unwrap();
        let pinned = PinnedInput {
            name: "fixture",
            url: "https://example.invalid/fixed",
            size: 4,
            sha256: [7; 32],
        };
        let error = verify_existing_download(&path, &pinned, &FixedDigest([8; 32])).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("Viber did not modify it"));
        assert!(message.contains("Move or remove"));
        assert_eq!(fs::read(&path).unwrap(), b"data");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn pinned_input_rejects_corrupted_digest_and_wrong_size() {
        let path = test_path("pinned");
        fs::write(&path, b"data").unwrap();
        let pinned = PinnedInput {
            name: "fixture",
            url: "https://example.invalid/fixed",
            size: 4,
            sha256: [7; 32],
        };
        assert!(
            pinned
                .open_verified(&path, &FixedDigest([8; 32]))
                .unwrap_err()
                .to_string()
                .contains("SHA-256")
        );
        assert!(pinned.open_verified(&path, &FixedDigest([7; 32])).is_ok());
        let wrong_size = PinnedInput { size: 5, ..pinned };
        assert!(
            wrong_size
                .open_verified(&path, &FixedDigest([7; 32]))
                .unwrap_err()
                .to_string()
                .contains("size")
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn artifact_directory_publication_never_replaces_a_race_winner() {
        let dir = test_path("artifact-publication");
        fs::create_dir(&dir).unwrap();
        let output = dir.join("published");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut workers = Vec::new();
        for value in [b"first".as_slice(), b"second".as_slice()] {
            let temporary = dir.join(String::from_utf8_lossy(value).as_ref());
            fs::create_dir(&temporary).unwrap();
            fs::write(temporary.join("artifact"), value).unwrap();
            let output = output.clone();
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                publish_artifact_directory(&temporary, &output)
            }));
        }
        let results: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter_map(|result| result.as_ref().err())
                .next()
                .unwrap()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(matches!(
            fs::read(output.join("artifact")).unwrap().as_slice(),
            b"first" | b"second"
        ));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_publication_exposes_only_complete_contents() {
        let dir = test_path("cache-dir");
        let path = dir.join("artifact");
        publish_atomic(&path, b"first").unwrap();
        publish_atomic(&path, b"replacement").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    fn test_path(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("viber-{label}-{}-{nonce}", std::process::id()))
    }
}
