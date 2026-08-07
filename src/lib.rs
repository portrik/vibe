//! Host-independent core and macOS Virtualization adapters for Viber.

use std::os::unix::net::UnixStream;

pub mod atomic_file;
pub mod cli;
pub mod guest_contract;
pub mod launch_plan;
pub mod maintenance;
pub mod networking;
pub mod project;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod provision;
pub mod ssh;
pub mod stream_proxy;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod supervisor;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod vm;

/// A close-on-exec local socket pair used by the networking helper.
#[must_use]
pub fn create_pipe() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    let (read_stream, write_stream) = UnixStream::pair().expect("create local socket pair");
    (read_stream.into(), write_stream.into())
}
