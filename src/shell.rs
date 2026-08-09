use std::os::{fd::OwnedFd, unix::net::UnixStream};

pub fn shell_single_quote(value: &str) -> String {
    value.replace('\'', r"'\''")
}

pub fn create_pipe() -> (OwnedFd, OwnedFd) {
    let (read_stream, write_stream) = UnixStream::pair().expect("Failed to create socket pair");
    (read_stream.into(), write_stream.into())
}
