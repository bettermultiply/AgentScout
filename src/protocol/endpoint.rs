use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs},
    os::unix::{
        fs::MetadataExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::Duration,
};

fn endpoint(value: &str) -> io::Result<Result<&Path, &str>> {
    if let Some(path) = value.strip_prefix("unix://") {
        if Path::new(path).is_absolute() && !path.contains(['\n', '\r']) {
            return Ok(Ok(Path::new(path)));
        }
    } else {
        let addr = value.strip_prefix("tcp://").unwrap_or(value);
        if !addr.is_empty() && !addr.contains("://") {
            return Ok(Err(addr));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("invalid Runtime endpoint {value:?}"),
    ))
}

pub enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}
macro_rules! stream {
    ($self:expr, $method:ident($($arg:expr),*)) => { match $self {
        Self::Tcp(s) => s.$method($($arg),*), Self::Unix(s) => s.$method($($arg),*),
    } };
}
impl Stream {
    pub fn connect(value: &str) -> io::Result<Self> {
        match endpoint(value)? {
            Ok(path) => UnixStream::connect(path).map(Self::Unix),
            Err(addr) => {
                let mut error = io::Error::other("no Runtime address resolved");
                for addr in addr.to_socket_addrs()? {
                    match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                        Ok(s) => return Ok(Self::Tcp(s)),
                        Err(e) => error = e,
                    }
                }
                Err(error)
            }
        }
    }
    pub fn unix_credentials(&self) -> io::Result<libc::ucred> {
        use std::os::fd::AsRawFd;
        let Self::Unix(socket) = self else {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "privileged runtime requires a Unix peer"));
        };
        let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut length = std::mem::size_of_val(&credentials) as libc::socklen_t;
        if unsafe { libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut credentials as *mut libc::ucred).cast(), &mut length) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(credentials)
    }

    pub fn prepare(&self) -> io::Result<()> {
        if let Self::Tcp(s) = self {
            s.set_nodelay(true)?;
        }
        stream!(self, set_write_timeout(Some(Duration::from_secs(5))))
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
            Self::Unix(s) => s.try_clone().map(Self::Unix),
        }
    }
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        stream!(self, shutdown(how))
    }
}
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        stream!(self, read(buf))
    }
}
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        stream!(self, write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        stream!(self, flush())
    }
}

pub enum Listener {
    Tcp(TcpListener),
    Unix {
        socket: UnixListener,
        path: PathBuf,
        identity: (u64, u64),
    },
}
impl Listener {
    pub fn bind(value: &str) -> io::Result<Self> {
        Self::bind_endpoint(value, false)
    }

    pub fn bind_with_parent(value: &str) -> io::Result<Self> {
        Self::bind_endpoint(value, true)
    }

    fn bind_endpoint(value: &str, create_parent: bool) -> io::Result<Self> {
        match endpoint(value)? {
            Ok(path) => {
                if create_parent && let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Never unlink a pre-existing pathname: it can belong to another listener.
                let socket = UnixListener::bind(path)?;
                let metadata = std::fs::symlink_metadata(path)?;
                Ok(Self::Unix {
                    socket,
                    path: path.to_owned(),
                    identity: (metadata.dev(), metadata.ino()),
                })
            }
            Err(addr) => TcpListener::bind(addr).map(Self::Tcp),
        }
    }
    pub fn endpoint(&self) -> io::Result<String> {
        match self {
            Self::Tcp(s) => Ok(s.local_addr()?.to_string()),
            Self::Unix { path, .. } => Ok(format!("unix://{}", path.display())),
        }
    }
    pub fn set_nonblocking(&self, enabled: bool) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_nonblocking(enabled),
            Self::Unix { socket, .. } => socket.set_nonblocking(enabled),
        }
    }
    pub fn accept(&self) -> io::Result<Stream> {
        match self {
            Self::Tcp(s) => s.accept().map(|(s, _)| Stream::Tcp(s)),
            Self::Unix { socket, .. } => socket.accept().map(|(s, _)| Stream::Unix(s)),
        }
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        if let Self::Unix { path, identity, .. } = self
            && std::fs::symlink_metadata(&*path).is_ok_and(|m| (m.dev(), m.ino()) == *identity)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}
