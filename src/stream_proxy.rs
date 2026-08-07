//! A bounded, host-independent bidirectional byte-stream proxy.
//!
//! The stream trait is deliberately small so a later macOS adapter can own and
//! duplicate a `VZVirtioSocketConnection` file descriptor without putting Apple
//! framework types in this module.

use std::{
    fmt,
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    os::unix::net::UnixStream,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

pub trait ProxyStream: Read + Write + Send + 'static {
    fn try_clone_stream(&self) -> io::Result<Self>
    where
        Self: Sized;
    fn shutdown_stream(&self, how: Shutdown) -> io::Result<()>;
}

impl ProxyStream for TcpStream {
    fn try_clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_stream(&self, how: Shutdown) -> io::Result<()> {
        self.shutdown(how)
    }
}

impl ProxyStream for UnixStream {
    fn try_clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_stream(&self, how: Shutdown) -> io::Result<()> {
        self.shutdown(how)
    }
}

#[derive(Clone, Debug)]
pub struct ProxyPool {
    inner: Arc<PoolInner>,
}

#[derive(Debug)]
struct PoolInner {
    active: AtomicUsize,
    maximum: usize,
}

impl ProxyPool {
    pub fn new(maximum_connections: usize) -> io::Result<Self> {
        if maximum_connections == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "proxy connection limit must be non-zero",
            ));
        }
        Ok(Self {
            inner: Arc::new(PoolInner {
                active: AtomicUsize::new(0),
                maximum: maximum_connections,
            }),
        })
    }

    pub fn active_connections(&self) -> usize {
        self.inner.active.load(Ordering::Acquire)
    }

    pub fn at_capacity(&self) -> bool {
        self.active_connections() >= self.inner.maximum
    }

    /// Start one proxy if a connection slot is available.
    pub fn start<L: ProxyStream, R: ProxyStream>(
        &self,
        left: L,
        right: R,
    ) -> Result<ProxyConnection<L, R>, StartError> {
        self.acquire()?;
        match ProxyConnection::spawn(left, right, Arc::clone(&self.inner)) {
            Ok(connection) => Ok(connection),
            Err(error) => {
                self.inner.active.fetch_sub(1, Ordering::AcqRel);
                Err(StartError::Io(error))
            }
        }
    }

    fn acquire(&self) -> Result<(), StartError> {
        let result =
            self.inner
                .active
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                    (active < self.inner.maximum).then_some(active + 1)
                });
        result.map(|_| ()).map_err(|_| StartError::AtCapacity)
    }
}

#[derive(Debug)]
pub enum StartError {
    AtCapacity,
    Io(io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AtCapacity => write!(formatter, "proxy is at connection capacity"),
            Self::Io(error) => write!(formatter, "could not start proxy: {error}"),
        }
    }
}

impl std::error::Error for StartError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyFailure {
    pub kind: io::ErrorKind,
    pub message: String,
}

type Completion = Arc<(Mutex<Option<Result<(), ProxyFailure>>>, Condvar)>;

/// Control handle for an in-flight connection.
///
/// Dropping this handle does not cancel the connection. Cancellation is explicit
/// so ownership can later move independently of a supervisor request object.
pub struct ProxyConnection<L: ProxyStream, R: ProxyStream> {
    left_control: L,
    right_control: R,
    completion: Completion,
}

impl<L: ProxyStream, R: ProxyStream> ProxyConnection<L, R> {
    fn spawn(left: L, right: R, pool: Arc<PoolInner>) -> io::Result<Self> {
        let left_control = left.try_clone_stream()?;
        let right_control = right.try_clone_stream()?;
        let left_emergency = left.try_clone_stream()?;
        let right_emergency = right.try_clone_stream()?;
        let left_read = left.try_clone_stream()?;
        let right_read = right.try_clone_stream()?;
        let completion: Completion = Arc::new((Mutex::new(None), Condvar::new()));
        let thread_completion = Arc::clone(&completion);

        // If this spawn fails, the caller rolls the reserved slot back; the
        // supervisor thread takes responsibility for it only after spawning.
        thread::Builder::new()
            .name("viber-stream-proxy".into())
            .spawn(move || {
                let left_to_right = thread::Builder::new()
                    .name("viber-proxy-left-to-right".into())
                    .spawn(move || copy_half(left_read, right));
                let right_to_left = thread::Builder::new()
                    .name("viber-proxy-right-to-left".into())
                    .spawn(move || copy_half(right_read, left));

                let result = match (left_to_right, right_to_left) {
                    (Ok(a), Ok(b)) => {
                        let first = join_copy(a);
                        let second = join_copy(b);
                        first.and(second)
                    }
                    (Err(error), Ok(other)) | (Ok(other), Err(error)) => {
                        let _ = left_emergency.shutdown_stream(Shutdown::Both);
                        let _ = right_emergency.shutdown_stream(Shutdown::Both);
                        let _ = other.join();
                        Err(ProxyFailure::from(error))
                    }
                    (Err(first), Err(_)) => Err(ProxyFailure::from(first)),
                };
                pool.active.fetch_sub(1, Ordering::AcqRel);
                let (lock, ready) = &*thread_completion;
                *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
                ready.notify_all();
            })?;

        Ok(Self {
            left_control,
            right_control,
            completion,
        })
    }

    /// Interrupt blocked reads and writes in both directions.
    pub fn cancel(&self) {
        let _ = self.left_control.shutdown_stream(Shutdown::Both);
        let _ = self.right_control.shutdown_stream(Shutdown::Both);
    }

    pub fn is_finished(&self) -> bool {
        self.completion
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    pub fn wait(&self) -> Result<(), ProxyFailure> {
        let (lock, ready) = &*self.completion;
        let mut result = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while result.is_none() {
            result = ready
                .wait(result)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        result.clone().expect("completion was checked")
    }

    pub fn wait_timeout(&self, timeout: Duration) -> Option<Result<(), ProxyFailure>> {
        let (lock, ready) = &*self.completion;
        let result = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (result, _) = ready
            .wait_timeout_while(result, timeout, |value| value.is_none())
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        result.clone()
    }
}

fn copy_half<S: ProxyStream, D: ProxyStream>(mut source: S, mut destination: D) -> io::Result<()> {
    match io::copy(&mut source, &mut destination) {
        Ok(_) => {
            destination.shutdown_stream(Shutdown::Write)?;
            Ok(())
        }
        Err(error) => {
            // An I/O failure is a full disconnect, unlike an orderly EOF. Wake
            // the peer copier instead of leaving it blocked forever.
            let _ = source.shutdown_stream(Shutdown::Both);
            let _ = destination.shutdown_stream(Shutdown::Both);
            Err(error)
        }
    }
}

fn join_copy(handle: thread::JoinHandle<io::Result<()>>) -> Result<(), ProxyFailure> {
    match handle.join() {
        Ok(result) => result.map_err(ProxyFailure::from),
        Err(_) => Err(ProxyFailure {
            kind: io::ErrorKind::Other,
            message: "proxy worker panicked".into(),
        }),
    }
}

impl From<io::Error> for ProxyFailure {
    fn from(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        os::unix::net::UnixStream,
        thread,
        time::Instant,
    };

    #[test]
    fn unix_socket_proxy_copies_in_both_directions() {
        let (mut left_client, left_proxy) = UnixStream::pair().unwrap();
        let (mut right_client, right_proxy) = UnixStream::pair().unwrap();
        let connection = ProxyPool::new(1)
            .unwrap()
            .start(left_proxy, right_proxy)
            .unwrap();

        left_client.write_all(b"left").unwrap();
        let mut from_left = [0; 4];
        right_client.read_exact(&mut from_left).unwrap();
        assert_eq!(&from_left, b"left");

        right_client.write_all(b"right").unwrap();
        let mut from_right = [0; 5];
        left_client.read_exact(&mut from_right).unwrap();
        assert_eq!(&from_right, b"right");

        left_client.shutdown(Shutdown::Both).unwrap();
        right_client.shutdown(Shutdown::Both).unwrap();
        assert!(connection.wait_timeout(Duration::from_secs(2)).is_some());
    }

    #[test]
    fn tcp_proxy_preserves_orderly_half_close() {
        let (mut left_client, left_proxy) = tcp_pair();
        let (mut right_client, right_proxy) = tcp_pair();
        let connection = ProxyPool::new(1)
            .unwrap()
            .start(left_proxy, right_proxy)
            .unwrap();

        left_client.write_all(b"request").unwrap();
        left_client.shutdown(Shutdown::Write).unwrap();
        let mut request = Vec::new();
        right_client.read_to_end(&mut request).unwrap();
        assert_eq!(request, b"request");

        right_client.write_all(b"response").unwrap();
        right_client.shutdown(Shutdown::Write).unwrap();
        let mut response = Vec::new();
        left_client.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"response");
        assert_eq!(
            connection.wait_timeout(Duration::from_secs(2)),
            Some(Ok(()))
        );
    }

    #[test]
    fn cancellation_interrupts_an_idle_connection() {
        let (_left_client, left_proxy) = UnixStream::pair().unwrap();
        let (_right_client, right_proxy) = UnixStream::pair().unwrap();
        let connection = ProxyPool::new(1)
            .unwrap()
            .start(left_proxy, right_proxy)
            .unwrap();
        connection.cancel();
        assert!(connection.wait_timeout(Duration::from_secs(2)).is_some());
    }

    #[test]
    fn abrupt_disconnect_terminates_proxy_work() {
        let (left_client, left_proxy) = tcp_pair();
        let (right_client, right_proxy) = tcp_pair();
        let connection = ProxyPool::new(1)
            .unwrap()
            .start(left_proxy, right_proxy)
            .unwrap();
        drop(left_client);
        drop(right_client);
        assert!(connection.wait_timeout(Duration::from_secs(2)).is_some());
    }

    #[test]
    fn pool_enforces_and_releases_connection_limit() {
        let pool = ProxyPool::new(1).unwrap();
        let (_left_client, left_proxy) = UnixStream::pair().unwrap();
        let (_right_client, right_proxy) = UnixStream::pair().unwrap();
        let first = pool.start(left_proxy, right_proxy).unwrap();
        assert_eq!(pool.active_connections(), 1);

        let (_extra_left_client, extra_left_proxy) = UnixStream::pair().unwrap();
        let (_extra_right_client, extra_right_proxy) = UnixStream::pair().unwrap();
        assert!(pool.at_capacity());
        assert!(matches!(
            pool.start(extra_left_proxy, extra_right_proxy),
            Err(StartError::AtCapacity)
        ));

        first.cancel();
        assert!(first.wait_timeout(Duration::from_secs(2)).is_some());
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.active_connections() != 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(pool.active_connections(), 0);

        let (_next_left_client, next_left_proxy) = UnixStream::pair().unwrap();
        let (_next_right_client, next_right_proxy) = UnixStream::pair().unwrap();
        let next = pool.start(next_left_proxy, next_right_proxy).unwrap();
        next.cancel();
        assert!(next.wait_timeout(Duration::from_secs(2)).is_some());
    }

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }
}
