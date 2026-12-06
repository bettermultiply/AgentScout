use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::RawFd;

use socket2::{Domain, Protocol, Socket, Type};

use crate::runtime::backends::filesystem::intercept::lsm::{self, Lsm};
use crate::runtime::process::ProcessCgroupManager;

#[repr(C)]
#[derive(Clone, Copy)]
struct Endpoint {
    ip: [u8; 16],
    port: u16,
    family: u16,
}

impl From<SocketAddr> for Endpoint {
    fn from(addr: SocketAddr) -> Self {
        let mut bytes = [0; 16];
        let family = match addr.ip().to_canonical() {
            IpAddr::V4(ip) => {
                bytes[..4].copy_from_slice(&ip.octets());
                libc::AF_INET
            }
            IpAddr::V6(ip) => {
                bytes = ip.octets();
                libc::AF_INET6
            }
        };
        Self {
            ip: bytes,
            port: addr.port().to_be(),
            family: family as u16,
        }
    }
}

impl Endpoint {
    fn socket(self) -> io::Result<SocketAddr> {
        let ip = match i32::from(self.family) {
            libc::AF_INET => IpAddr::from(<[u8; 4]>::try_from(&self.ip[..4]).unwrap()),
            libc::AF_INET6 => IpAddr::from(self.ip),
            _ => return Err(io::Error::other("invalid original address family")),
        };
        Ok(SocketAddr::new(ip, u16::from_be(self.port)))
    }
}

#[repr(C)]
struct Connection {
    source: [u8; 16],
    destination: Endpoint,
    source_port: u16,
    pad: u16,
}

#[repr(C)]
struct Original {
    destination: Endpoint,
    pad: u32,
    cgroup_id: u64,
}

#[repr(C)]
struct CommandState {
    environment: u64,
    denied: u32,
    pad: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Maps {
    commands: RawFd,
    environments: RawFd,
    holders: RawFd,
    connections: RawFd,
}

impl Maps {
    pub(super) fn install(
        manager: &mut ProcessCgroupManager,
        resolvers: &[IpAddr],
    ) -> io::Result<(Lsm, Self, [TcpListener; 2])> {
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
        socket.set_only_v6(true)?;
        socket.bind(&SocketAddr::from((Ipv6Addr::LOCALHOST, 0)).into())?;
        socket.listen(128)?;
        let listeners = [v4, socket.into()];
        let root = std::fs::File::open(
            manager
                .root
                .as_ref()
                .ok_or_else(|| io::Error::other("cgroup delegation unavailable"))?,
        )?;
        let hooks = Lsm::attach_cgroup(
            include_bytes!(concat!(env!("OUT_DIR"), "/net_redirect.bpf.o")),
            &root,
            5,
        )?;
        let ports = hooks.map_fd(c"proxy_ports")?;
        for (index, listener) in listeners.iter().enumerate() {
            listener.set_nonblocking(true)?;
            lsm::update(
                ports,
                &(index as u32),
                &listener.local_addr()?.port().to_be(),
                0,
            )?;
        }
        let resolver_map = hooks.map_fd(c"resolvers")?;
        for ip in resolvers {
            lsm::update(
                resolver_map,
                &Endpoint::from(SocketAddr::new(*ip, 53)),
                &1_u8,
                0,
            )?;
        }
        let maps = Self {
            commands: hooks.map_fd(c"cmd_net_state")?,
            environments: hooks.map_fd(c"env_net_mode")?,
            holders: hooks.map_fd(c"holder_cgroups")?,
            connections: hooks.map_fd(c"conn_meta_map")?,
        };
        let pins = manager.prepare_pins("net")?;
        if let Err(error) = hooks.pin(&pins) {
            let _ = std::fs::remove_dir_all(&pins);
            return Err(error);
        }
        Ok((hooks, maps, listeners))
    }

    pub(super) fn environment(self, group: u64, mode: u32) -> io::Result<()> {
        lsm::update(self.environments, &group, &mode, 0)
    }

    pub(super) fn holder(self, group: u64) -> io::Result<()> {
        lsm::update(self.holders, &group, &1_u8, 0)
    }

    pub(super) fn clear_environment(self, holder: u64, background: u64) -> io::Result<()> {
        lsm::delete(self.environments, &background)?;
        lsm::delete(self.holders, &holder)
    }

    pub(super) fn command(self, group: u64, environment: u64) -> io::Result<()> {
        lsm::update(
            self.commands,
            &group,
            &CommandState {
                environment,
                denied: 0,
                pad: 0,
            },
            1,
        )
    }

    pub(super) fn denied(self, group: u64) -> io::Result<bool> {
        let state: CommandState = unsafe { lsm::lookup(self.commands, &group) }?;
        Ok(state.denied != 0)
    }

    pub(super) fn clear_command(self, group: u64) -> io::Result<()> {
        lsm::delete(self.commands, &group)
    }

    pub(super) fn original(self, stream: &TcpStream) -> io::Result<(u64, SocketAddr)> {
        let source = Endpoint::from(stream.peer_addr()?);
        let destination = Endpoint::from(stream.local_addr()?);
        let flow = Connection {
            source: source.ip,
            destination,
            source_port: u16::from_be(source.port),
            pad: 0,
        };
        let original: Original = unsafe { lsm::take(self.connections, &flow) }?;
        Ok((original.cgroup_id, original.destination.socket()?))
    }
}
