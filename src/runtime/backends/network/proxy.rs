use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rustls::{ClientConnection, StreamOwned, pki_types::ServerName};

use super::http::{Inspection, Request, dns_name, domain_matches};
use super::simulate::{NetRequest, NetSimulator, SimulatableRegistry};
use super::tls::{self, Ca};
use super::{DomainEffect, EffectMode, IO_TIMEOUT, State};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn forward(
    shared: &Mutex<State>,
    key: u64,
    client: TcpStream,
    target: SocketAddr,
    ca: &Ca,
    registry: &SimulatableRegistry,
) -> io::Result<()> {
    let ip = target.ip().to_string();
    let Some((full_deny, methods)) = shared.lock().unwrap().rules(key, |rules| {
        let (full_deny, methods) = match rules {
            DomainEffect::Mode(mode) => (*mode == EffectMode::Deny, false),
            DomainEffect::Conditional(rules) => (
                rules.iter().any(|rule| {
                    rule.mode == EffectMode::Deny && rule.domain.is_none() && rule.method.is_none()
                }),
                rules.iter().any(|rule| rule.method.is_some()),
            ),
        };
        (full_deny, methods)
    }) else {
        return Ok(());
    };
    let proxy = Proxy {
        shared,
        key,
        target,
    };
    if full_deny {
        proxy.decide(&ip, None, false, false);
        return Ok(());
    }

    let mut input = TimedSocket {
        socket: &client,
        deadline: Instant::now() + IO_TIMEOUT,
    };
    let mut first = [0];
    client.set_read_timeout(Some(IO_TIMEOUT))?;
    match client.peek(&mut first) {
        Ok(1) => (),
        Ok(_) | Err(_) => {
            proxy.decide(&ip, None, false, false);
            return Ok(());
        }
    }
    if first[0] == 22 {
        let (accepted, prefix) = tls::hello(&client, input.deadline);
        let sni = accepted
            .as_ref()
            .ok()
            .and_then(|accepted| accepted.client_hello().server_name().and_then(dns_name));
        if let (Ok(accepted), Some(host)) = (accepted, &sni) {
            if methods || registry.matches_host(host) {
                let config = match ca.server(host) {
                    Ok(config) => config,
                    Err(error) => {
                        proxy.decide(host, None, false, false);
                        return Err(error);
                    }
                };
                let connection = match accepted.into_connection(config) {
                    Ok(connection) => connection,
                    Err((error, mut alert)) => {
                        let _ = alert.write_all(&mut input);
                        proxy.decide(host, None, false, false);
                        return Err(io::Error::other(error));
                    }
                };
                let mut stream = StreamOwned::new(connection, input);
                let mut bytes = Vec::new();
                let request =
                    Request::read_head(&mut stream, &mut bytes, Instant::now() + IO_TIMEOUT);
                stream.sock.deadline = Instant::now() + REQUEST_TIMEOUT;
                proxy.http(&mut stream, request, Some((host, ca)), registry)?;
                stream.conn.send_close_notify();
                return stream.flush();
            }
        }
        let known_sni = sni.is_some() && !methods;
        if proxy.decide(sni.as_deref().unwrap_or(&ip), None, known_sni, false) == EffectMode::Allow
        {
            proxy.tunnel(client, &prefix)?;
        }
        return Ok(());
    }

    let mut prefix = Vec::new();
    let request = Request::read_head(&mut input, &mut prefix, Instant::now() + IO_TIMEOUT);
    if let Inspection::Unknown = request {
        if proxy.decide(&ip, None, false, false) == EffectMode::Allow {
            proxy.tunnel(client, &prefix)?;
        }
    } else {
        input.deadline = Instant::now() + REQUEST_TIMEOUT;
        proxy.http(&mut input, request, None, registry)?;
    }
    Ok(())
}

struct Proxy<'a> {
    shared: &'a Mutex<State>,
    key: u64,
    target: SocketAddr,
}

impl Proxy<'_> {
    fn http(
        &self,
        client: &mut (impl Read + Write),
        inspection: Inspection,
        tls: Option<(&str, &Ca)>,
        registry: &SimulatableRegistry,
    ) -> io::Result<()> {
        let Inspection::Request(mut request) = inspection else {
            let ip = self.target.ip().to_string();
            if self.decide(tls.map_or(&ip, |(sni, _)| sni), None, false, false) == EffectMode::Allow
            {
                client.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
            }
            return Ok(());
        };
        let known = tls.is_none_or(|(sni, _)| sni == request.host);
        let simulator = known.then(|| registry.find(&request)).flatten();
        let mode = self.decide(
            &request.host,
            Some(&request.method),
            known,
            simulator.is_some(),
        );
        if !known || mode > EffectMode::Simulate {
            return Ok(());
        }
        request.read_body(client, Instant::now() + REQUEST_TIMEOUT)?;
        if mode == EffectMode::Simulate {
            return self.simulate(client, &request, simulator.unwrap());
        }
        let upstream = self.connect()?;
        let stream = TimedSocket {
            socket: &upstream,
            deadline: Instant::now() + REQUEST_TIMEOUT,
        };
        if let Some((sni, ca)) = tls {
            let name = ServerName::try_from(sni.to_owned()).map_err(io::Error::other)?;
            let mut upstream = StreamOwned::new(
                ClientConnection::new(ca.client.clone(), name).map_err(io::Error::other)?,
                stream,
            );
            request.write(&mut upstream)?;
            io::copy(&mut upstream, client)?;
        } else {
            let mut stream = stream;
            request.write(&mut stream)?;
            io::copy(&mut stream, client)?;
        }
        client.flush()
    }

    fn simulate(
        &self,
        client: &mut impl Write,
        request: &Request,
        simulator: &dyn NetSimulator,
    ) -> io::Result<()> {
        let response = simulator.simulate(NetRequest {
            host: &request.host,
            method: &request.method,
            path: &request.path,
            body: &request.body,
        });
        let mut state = self.shared.lock().unwrap();
        if state.connections[&self.key].closed {
            return Ok(());
        }
        match response {
            Ok(response) if (200..=599).contains(&response.status) => {
                state.observe(
                    self.key,
                    EffectMode::Simulate,
                    &request.host,
                    self.target.port(),
                    Some(&request.method),
                    true,
                );
                drop(state);
                response.write(client)
            }
            _ => {
                state.observe(
                    self.key,
                    EffectMode::Block,
                    &request.host,
                    self.target.port(),
                    Some(&request.method),
                    false,
                );
                Ok(())
            }
        }
    }

    fn decide(&self, host: &str, method: Option<&str>, known: bool, simulator: bool) -> EffectMode {
        let mut state = self.shared.lock().unwrap();
        let Some(mode) = state.rules(self.key, |rules| {
            if !known {
                return rules.upper_bound();
            }
            match rules {
                DomainEffect::Mode(mode) => *mode,
                DomainEffect::Conditional(rules) => rules
                    .iter()
                    .filter(|rule| {
                        rule.domain
                            .as_ref()
                            .is_none_or(|domain| domain_matches(domain, host))
                            && rule
                                .method
                                .as_ref()
                                .is_none_or(|given| method == Some(given.as_str()))
                    })
                    .map(|rule| rule.mode)
                    .max()
                    .unwrap_or(EffectMode::Allow),
            }
        }) else {
            return EffectMode::Block;
        };
        let mode = if mode == EffectMode::Simulate && !simulator {
            EffectMode::Block
        } else {
            mode
        };
        if mode != EffectMode::Simulate {
            state.observe(self.key, mode, host, self.target.port(), method, false);
        }
        mode
    }

    fn connect(&self) -> io::Result<TcpStream> {
        let upstream = TcpStream::connect_timeout(&self.target, IO_TIMEOUT)?;
        let mut state = self.shared.lock().unwrap();
        let connection = state.connections.get_mut(&self.key).unwrap();
        if connection.closed {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "network action closed",
            ));
        }
        connection.upstream = Some(upstream.try_clone()?);
        Ok(upstream)
    }

    fn tunnel(&self, client: TcpStream, prefix: &[u8]) -> io::Result<()> {
        let mut upstream = self.connect()?;
        client.set_read_timeout(None)?;
        client.set_write_timeout(None)?;
        upstream.write_all(prefix)?;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _ = io::copy(&mut &client, &mut &upstream);
                let _ = upstream.shutdown(Shutdown::Write);
            });
            let result = io::copy(&mut &upstream, &mut &client);
            let _ = client.shutdown(Shutdown::Both);
            result.map(|_| ())
        })
    }
}

struct TimedSocket<'a> {
    socket: &'a TcpStream,
    deadline: Instant,
}

impl TimedSocket<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "network proxy deadline elapsed",
            ));
        }
        Ok(remaining)
    }
}

impl Read for TimedSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket.set_read_timeout(Some(self.remaining()?))?;
        self.socket.read(buf)
    }
}

impl Write for TimedSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket.set_write_timeout(Some(self.remaining()?))?;
        self.socket.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
