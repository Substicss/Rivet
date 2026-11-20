//! TCP + TLS transport. TLS uses the OS stack (SChannel on Windows), so
//! certificate validation is done against the system trust store and can't be
//! turned off from here.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often a blocked read/write wakes up to check for an abort request.
/// On Windows, shutting a socket down from another thread does not reliably
/// wake a thread blocked in `recv`, so blocking calls poll instead.
const POLL: Duration = Duration::from_millis(250);

/// TCP stream whose blocking reads and writes can be aborted from another
/// thread within [`POLL`], and which time out after `idle` with no progress.
/// TLS sits on top of this, so it never sees the internal poll timeouts.
pub struct NetStream {
    s: TcpStream,
    abort: Arc<AtomicBool>,
    idle: Duration,
}

impl NetStream {
    fn wait<T>(&self, start: Instant, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        loop {
            match f() {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if self.abort.load(Ordering::Relaxed) {
                        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "aborted"));
                    }
                    if start.elapsed() >= self.idle {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("no data for {} s", self.idle.as_secs_f32()),
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                r => return r,
            }
        }
    }
}

impl Read for NetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.abort.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "aborted"));
        }
        let start = Instant::now();
        let s = &self.s;
        self.wait(start, || (&*s).read(&mut *buf))
    }
}

impl Write for NetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.abort.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "aborted"));
        }
        let start = Instant::now();
        let s = &self.s;
        self.wait(start, || (&*s).write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        (&self.s).flush()
    }
}

#[derive(Clone, Debug)]
pub struct NetOptions {
    pub connect_timeout: Duration,
    /// A read that makes no progress for this long fails with `TimedOut`.
    pub read_timeout: Duration,
    pub nodelay: bool,
    /// Explicit SO_RCVBUF. `None` keeps OS receive-window auto-tuning, which on
    /// Windows is disabled by setting SO_RCVBUF, so `None` is the default.
    /// On real internet links auto-tuning matched or beat every fixed size
    /// tried, and small fixed buffers capped the TCP window badly.
    pub recv_buffer: Option<usize>,
    /// Offer HTTP/2 in the TLS handshake (ALPN "h2" before "http/1.1").
    pub http2: bool,
    /// Speak HTTP/2 to plain-HTTP servers without negotiating ("h2c with
    /// prior knowledge"). For tests: real servers negotiate it over TLS.
    pub h2c: bool,
}

impl Default for NetOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(30),
            nodelay: true,
            recv_buffer: None,
            http2: false,
            h2c: false,
        }
    }
}

/// A connected byte stream, plain or TLS.
pub enum Transport {
    Plain(NetStream),
    #[cfg(windows)]
    Tls(Box<schannel::tls_stream::TlsStream<NetStream>>),
}

impl Read for Transport {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.read(buf),
            #[cfg(windows)]
            Transport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(s) => s.write(buf),
            #[cfg(windows)]
            Transport::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Transport::Plain(s) => s.flush(),
            #[cfg(windows)]
            Transport::Tls(s) => s.flush(),
        }
    }
}

impl Transport {
    /// The server chose HTTP/2 in the TLS handshake.
    pub fn is_h2(&self) -> bool {
        match self {
            Transport::Plain(_) => false,
            #[cfg(windows)]
            Transport::Tls(s) => s.negotiated_application_protocol().ok().flatten().as_deref() == Some(b"h2"),
        }
    }
}

/// The TLS handshake failed because the server only speaks protocols we
/// didn't offer (e.g. HTTP/2 only).
pub fn is_alpn_mismatch(e: &ConnectError) -> bool {
    // SEC_E_APPLICATION_PROTOCOL_MISMATCH
    matches!(e, ConnectError::Tls(x) if x.raw_os_error() == Some(0x8009_0367_u32 as i32))
}

/// Lets another thread abort a blocked read or write (cancel, pause, stall).
#[derive(Debug)]
pub struct ShutdownHandle {
    sock: TcpStream,
    abort: Arc<AtomicBool>,
}

impl ShutdownHandle {
    pub fn shutdown(&self) {
        self.abort.store(true, Ordering::Relaxed);
        let _ = self.sock.shutdown(Shutdown::Both);
    }
}

/// Error from [`connect`], split so callers can give a precise message.
#[derive(Debug)]
pub enum ConnectError {
    Resolve(io::Error),
    Connect(io::Error),
    Tls(io::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Resolve(e) => write!(f, "could not resolve host: {e}"),
            ConnectError::Connect(e) => write!(f, "could not connect: {e}"),
            ConnectError::Tls(e) => write!(f, "TLS handshake / certificate check failed: {e}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// Resolve `host`, connect to the first address that answers, optionally wrap in
/// TLS (with SNI + ALPN "http/1.1"), and apply socket options.
pub fn connect(
    host: &str,
    port: u16,
    tls: bool,
    opts: &NetOptions,
) -> Result<(Transport, ShutdownHandle), ConnectError> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(ConnectError::Resolve)?
        .collect();
    if addrs.is_empty() {
        return Err(ConnectError::Resolve(io::Error::new(
            io::ErrorKind::NotFound,
            "no addresses",
        )));
    }
    let mut last_err = None;
    let mut stream = None;
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, opts.connect_timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = match stream {
        Some(s) => s,
        None => return Err(ConnectError::Connect(last_err.unwrap())),
    };
    stream
        .set_nodelay(opts.nodelay)
        .map_err(ConnectError::Connect)?;
    let poll = POLL.min(opts.read_timeout);
    stream
        .set_read_timeout(Some(poll))
        .map_err(ConnectError::Connect)?;
    stream
        .set_write_timeout(Some(poll))
        .map_err(ConnectError::Connect)?;
    if let Some(size) = opts.recv_buffer {
        set_recv_buffer(&stream, size);
    }
    let abort = Arc::new(AtomicBool::new(false));
    let handle = ShutdownHandle {
        sock: stream.try_clone().map_err(ConnectError::Connect)?,
        abort: abort.clone(),
    };
    let stream = NetStream {
        s: stream,
        abort,
        idle: opts.read_timeout,
    };

    if !tls {
        return Ok((Transport::Plain(stream), handle));
    }
    tls_wrap(host, stream, opts.http2).map(|t| (t, handle))
}

#[cfg(windows)]
fn tls_wrap(host: &str, stream: NetStream, http2: bool) -> Result<Transport, ConnectError> {
    use schannel::schannel_cred::{Direction, SchannelCred};
    use schannel::tls_stream::{Builder, HandshakeError};
    let cred = SchannelCred::builder()
        .acquire(Direction::Outbound)
        .map_err(ConnectError::Tls)?;
    // Default builder: hostname checking ON, chain validated with
    // CERT_CHAIN_POLICY_SSL against the system store. Never relaxed.
    let mut b = Builder::new();
    if http2 {
        b.domain(host).request_application_protocols(&[b"h2", b"http/1.1"]);
    } else {
        b.domain(host).request_application_protocols(&[b"http/1.1"]);
    }
    match b.connect(cred, stream) {
        Ok(s) => Ok(Transport::Tls(Box::new(s))),
        Err(HandshakeError::Failure(e)) => Err(ConnectError::Tls(e)),
        Err(HandshakeError::Interrupted(_)) => Err(ConnectError::Tls(io::Error::new(
            io::ErrorKind::TimedOut,
            "handshake interrupted",
        ))),
    }
}

#[cfg(not(windows))]
fn tls_wrap(_host: &str, _stream: NetStream, _http2: bool) -> Result<Transport, ConnectError> {
    Err(ConnectError::Tls(io::Error::new(
        io::ErrorKind::Unsupported,
        "TLS backend not implemented on this platform yet",
    )))
}

#[cfg(windows)]
fn set_recv_buffer(stream: &TcpStream, size: usize) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_RCVBUF, SOL_SOCKET, setsockopt};
    let v: i32 = size.min(i32::MAX as usize) as i32;
    // SAFETY: valid socket for the lifetime of `stream`; optval points at an i32.
    unsafe {
        setsockopt(
            stream.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_RCVBUF,
            (&v as *const i32).cast(),
            std::mem::size_of::<i32>() as i32,
        );
    }
}

#[cfg(not(windows))]
fn set_recv_buffer(_stream: &TcpStream, _size: usize) {}
