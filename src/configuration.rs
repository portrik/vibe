use std::time::Duration;

pub const DEBIAN_COMPRESSED_DISK_URL: &str = "https://cloud.debian.org/images/cloud/trixie/20260112-2355/debian-13-nocloud-arm64-20260112-2355.tar.xz";
pub const DEBIAN_COMPRESSED_SHA: &str = "6ab9be9e6834adc975268367f2f0235251671184345c34ee13031749fdfbf66fe4c3aafd949a2d98550426090e9ac645e79009c51eb0eefc984c15786570bb38";
pub const DEBIAN_COMPRESSED_SIZE_BYTES: u64 = 280901576;
pub const SHARED_DIRECTORIES_TAG: &str = "shared";

pub const BYTES_PER_MB: u64 = 1024 * 1024;
pub const DEFAULT_CPU_COUNT: usize = 2;
pub const DEFAULT_RAM_MB: u64 = 2048;
pub const DEFAULT_RAM_BYTES: u64 = DEFAULT_RAM_MB * BYTES_PER_MB;
pub const DEFAULT_DISK_GB: u64 = 100;

pub const START_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_EXPECT_TIMEOUT: Duration = Duration::from_secs(30);
pub const LOGIN_EXPECT_TIMEOUT: Duration = Duration::from_secs(120);
pub const SCRIPT_ACTION_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
pub const LOGIN_ACTION_INPUT_CHUNK_BYTES: usize = 256;
pub const LOGIN_ACTION_INPUT_CHUNK_DELAY: Duration = Duration::from_millis(10);

pub const PROVISION_SUCCESS_MARKER: &str = "VIBE_PROVISION_SUCCESS";

pub const DEFAULT_IMAGE_NAME: &str = "default";
pub const INSTANCE_DIR_NAME: &str = ".vibe";
pub const INSTANCE_DISK_IMAGE_NAME: &str = "instance.raw";
