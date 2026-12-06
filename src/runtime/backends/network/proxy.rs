use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::{Response, Version};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, timeout_at};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::http::{MAX_BODY, MAX_HEADER, Request, domain_matches, strip_hop_headers};
use crate::runtime::eec::{Coordinator, HttpResponse, Invocation};
use super::tls::{self, Ca};
use super::{DomainEffect, EffectMode, IO_TIMEOUT, State};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
type Reply = Response<UnsyncBoxBody<Bytes, io::Error>>;

pub(super) struct Proxy {
    pub(super) shared: Arc<Mutex<State>>,
    pub(super) key: u64,
    pub(super) target: SocketAddr,
    pub(super) ca: Arc<Ca>,
    pub(super) registry: Arc<Coordinator>,
    pub(super) requests: Arc<Semaphore>,
}

impl Proxy {
    pub(super) async fn forward(self, client: TcpStream, mut closed: watch::Receiver<bool>) {
        let connection = Arc::new(self).inspect(client, closed.clone());
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => {},
            _ = connection => {},
        }
    }

    async fn inspect(
        self: Arc<Self>,
        mut client: TcpStream,
        closed: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let ip = self.target.ip().to_string();
        let Some((full_deny, methods)) =
            self.shared
                .lock()
                .unwrap()
                .rules(self.key, |rules| match rules {
                    DomainEffect::Mode(mode) => (*mode == EffectMode::Deny, false),
                    DomainEffect::Conditional(rules) => (
                        rules.iter().any(|rule| {
                            rule.mode == EffectMode::Deny
                                && rule.domain.is_none()
                                && rule.method.is_none()
                        }),
                        rules.iter().any(|rule| rule.method.is_some()),
                    ),
                })
        else {
            return Ok(());
        };
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut first = [0];
        if full_deny
            || !matches!(
                timeout_at(deadline, client.peek(&mut first)).await,
                Ok(Ok(1))
            )
        {
            self.decide(&ip, None, false, false, true);
            return Ok(());
        }
        let mut prefix = Vec::new();
        if first[0] == 22 {
            let sni = timeout_at(deadline, tls::hello(&mut client, &mut prefix))
                .await
                .ok()
                .and_then(Result::ok)
                .flatten();
            if let Some(host) = sni
                .as_ref()
                .filter(|host| methods || self.registry.matches_host(host))
            {
                let ca = self.ca.clone();
                let name = host.clone();
                let handshake = async {
                    let config = tokio::task::spawn_blocking(move || ca.server(&name))
                        .await
                        .map_err(io::Error::other)??;
                    TlsAcceptor::from(config)
                        .accept(replay(client, prefix))
                        .await
                };
                match timeout_at(deadline, handshake).await {
                    Ok(Ok(stream)) => {
                        let h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
                        return self.serve(stream, h2, sni, closed).await;
                    }
                    _ => {
                        self.decide(host, None, false, false, true);
                        return Ok(());
                    }
                }
            }
            if self.decide(
                sni.as_deref().unwrap_or(&ip),
                None,
                sni.is_some() && !methods,
                false,
                true,
            ) == EffectMode::Allow
            {
                self.tunnel(client, prefix).await?;
            }
            return Ok(());
        }
        match timeout_at(deadline, plaintext(&mut client, &mut prefix)).await {
            Ok(Ok(Some(h2))) => self.serve(replay(client, prefix), h2, None, closed).await,
            Ok(Ok(None)) => {
                if self.decide(&ip, None, false, false, true) == EffectMode::Allow {
                    self.tunnel(client, prefix).await?;
                }
                Ok(())
            }
            _ => {
                self.decide(&ip, None, false, false, true);
                Ok(())
            }
        }
    }

    async fn serve(
        self: Arc<Self>,
        io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        h2: bool,
        sni: Option<String>,
        closed: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let sni = sni.map(Arc::<str>::from);
        let service = hyper::service::service_fn(|request| {
            let proxy = self.clone();
            let sni = sni.clone();
            let mut closed = closed.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = closed.wait_for(|closed| *closed) => Err(io::Error::other("network connection closed")),
                    result = proxy.request(request, sni.as_deref(), h2) => result,
                }
            }
        });
        let io = TokioIo::new(io);
        let result = if h2 {
            hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .max_header_list_size(MAX_HEADER as u32)
                .max_concurrent_streams(16)
                .timer(TokioTimer::new())
                .keep_alive_interval(Some(REQUEST_TIMEOUT))
                .keep_alive_timeout(IO_TIMEOUT)
                .serve_connection(io, service)
                .await
        } else {
            hyper::server::conn::http1::Builder::new()
                .max_headers(96)
                .max_header_size(MAX_HEADER)
                .max_buf_size(MAX_HEADER)
                .timer(TokioTimer::new())
                .header_read_timeout(IO_TIMEOUT)
                .serve_connection(io, service)
                .await
        };
        if let Err(error) = result {
            if error.is_parse() || error.is_timeout() || error.is_incomplete_message() {
                let ip = self.target.ip().to_string();
                self.decide(sni.as_deref().unwrap_or(&ip), None, false, false, true);
            }
            return Err(io::Error::other(error));
        }
        Ok(())
    }

    async fn request(
        &self,
        mut request: hyper::Request<Incoming>,
        sni: Option<&str>,
        h2: bool,
    ) -> io::Result<Reply> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let description = Request::inspect(&request, sni.is_some());
        let known = description
            .as_ref()
            .filter(|request| sni.is_none_or(|host| host == request.host));
        let blocked = || io::Error::other("network request rejected");
        let Some(info) = known else {
            let ip = self.target.ip().to_string();
            self.decide(sni.unwrap_or(&ip), None, false, false, !h2);
            return Err(blocked());
        };
        let matches = self.registry.matches_network(&info.host, &info.method, &info.path);
        let mode = self.decide(
            &info.host,
            Some(&info.method),
            true,
            matches,
            !h2,
        );
        if mode > EffectMode::Simulate {
            return Err(blocked());
        }
        let permit = self
            .requests
            .clone()
            .try_acquire_owned()
            .map_err(io::Error::other)?;
        timeout_at(deadline, async {
            strip_hop_headers(request.headers_mut())?;
            let (parts, body) = request.into_parts();
            let collected = Limited::new(body, MAX_BODY)
                .collect()
                .await
                .map_err(io::Error::other)?;
            if collected.trailers().is_some() {
                return Err(blocked());
            }
            let body = collected.to_bytes();
            if mode == EffectMode::Simulate {
                let environment = self.shared.lock().unwrap().connections.get(&self.key)
                    .map(|connection| connection.environment.clone()).ok_or_else(blocked)?;
                let mut headers: Vec<_> = parts.headers.iter().map(|(name, value)|
                    (name.to_string(), value.as_bytes().to_vec())).collect();
                if !parts.headers.contains_key(header::HOST) {
                    headers.push(("host".into(), info.authority.as_bytes().to_vec()));
                }
                let invocation = Invocation::Http {
                    scheme: if sni.is_some() { "https" } else { "http" },
                    host: info.host.clone(), port: self.target.port(), target_ip: self.target.ip(), method: info.method.clone(),
                    path: info.path.clone(), headers, body: body.to_vec(),
                };
                let registry = self.registry.clone();
                let response = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    registry.simulate(&environment, invocation)
                })
                .await
                .map_err(io::Error::other)?
                .and_then(|simulation| serde_json::from_value::<HttpResponse>(simulation.result).map_err(io::Error::other));
                let mut state = self.shared.lock().unwrap();
                if state.rules(self.key, |_| ()).is_none() {
                    return Err(blocked());
                }
                if let Ok(response) = response
                    && (200..=599).contains(&response.status)
                {
                    state.observe(
                        self.key,
                        EffectMode::Simulate,
                        &info.host,
                        self.target.port(),
                        Some(&info.method),
                        true,
                        false,
                    );
                    let mut reply = Response::builder().status(response.status)
                        .header("x-ascout-source", "simulator");
                    for (name, value) in response.headers {
                        reply = reply.header(name, value);
                    }
                    return Ok(reply.body(
                            Full::new(Bytes::from(response.body))
                                .map_err(|never| match never {})
                                .boxed_unsync(),
                        )
                        .map_err(io::Error::other)?);
                }
                state.observe(
                    self.key,
                    EffectMode::Block,
                    &info.host,
                    self.target.port(),
                    Some(&info.method),
                    false,
                    !h2,
                );
                return Err(blocked());
            }
            if self
                .shared
                .lock()
                .unwrap()
                .rules(self.key, |_| ())
                .is_none()
            {
                return Err(blocked());
            }
            let upstream = self.connect().await?;
            let request = hyper::Request::from_parts(parts, Full::new(body));
            let (stream, upstream_h2) = if let Some(name) = sni {
                let name = name.to_owned().try_into().map_err(io::Error::other)?;
                let stream = timeout_at(
                    Instant::now() + IO_TIMEOUT,
                    TlsConnector::from(self.ca.client.clone()).connect(name, upstream),
                )
                .await??;
                let upstream_h2 = stream.get_ref().1.alpn_protocol() == Some(b"h2");
                (tokio_rustls::TlsStream::from(stream), upstream_h2)
            } else {
                return relay(upstream, h2, false, request, info, deadline, permit).await;
            };
            relay(stream, upstream_h2, true, request, info, deadline, permit).await
        })
        .await?
    }

    fn decide(
        &self,
        host: &str,
        method: Option<&str>,
        known: bool,
        simulator: bool,
        close: bool,
    ) -> EffectMode {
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
            state.observe(
                self.key,
                mode,
                host,
                self.target.port(),
                method,
                false,
                close,
            );
        }
        mode
    }

    async fn connect(&self) -> io::Result<TcpStream> {
        Ok(timeout_at(Instant::now() + IO_TIMEOUT, TcpStream::connect(self.target)).await??)
    }

    async fn tunnel(&self, mut client: TcpStream, prefix: Vec<u8>) -> io::Result<()> {
        let mut upstream = self.connect().await?;
        timeout_at(Instant::now() + IO_TIMEOUT, upstream.write_all(&prefix)).await??;
        tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        Ok(())
    }
}

async fn plaintext(client: &mut TcpStream, prefix: &mut Vec<u8>) -> io::Result<Option<bool>> {
    let mut buffer = [0; 1024];
    while prefix.len() < MAX_HEADER {
        let limit = buffer.len().min(MAX_HEADER - prefix.len());
        let size = client.read(&mut buffer[..limit]).await?;
        if size == 0 {
            return Ok(None);
        }
        prefix.extend_from_slice(&buffer[..size]);
        if prefix.starts_with(H2_PREFACE) {
            return Ok(Some(true));
        }
        if H2_PREFACE.starts_with(prefix) {
            continue;
        }
        let mut headers = [];
        let mut parser = httparse::Request::new(&mut headers);
        let line = prefix.iter().position(|byte| *byte == b'\n');
        match parser.parse(line.map_or(prefix.as_slice(), |end| &prefix[..=end])) {
            _ if parser.version.is_some() => return Ok(Some(false)),
            Err(_) => return Ok(None),
            _ => (),
        }
    }
    Err(io::Error::other("protocol detection exceeds header limit"))
}

fn replay(
    socket: TcpStream,
    prefix: Vec<u8>,
) -> impl AsyncRead + AsyncWrite + Unpin + Send + 'static {
    let (read, write) = socket.into_split();
    tokio::io::join(std::io::Cursor::new(prefix).chain(read), write)
}

async fn relay(
    upstream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    h2: bool,
    tls: bool,
    mut request: hyper::Request<Full<Bytes>>,
    info: &Request,
    deadline: Instant,
    permit: OwnedSemaphorePermit,
) -> io::Result<Reply> {
    request.headers_mut().remove(header::CONTENT_LENGTH);
    request.headers_mut().remove(header::HOST);
    if h2 {
        *request.version_mut() = Version::HTTP_2;
        *request.uri_mut() = hyper::Uri::builder()
            .scheme(if tls { "https" } else { "http" })
            .authority(info.authority.to_str().map_err(io::Error::other)?)
            .path_and_query(info.path.as_str())
            .build()
            .map_err(io::Error::other)?;
    } else {
        *request.version_mut() = Version::HTTP_11;
        *request.uri_mut() = info.path.parse().map_err(io::Error::other)?;
        request
            .headers_mut()
            .insert(header::HOST, info.authority.clone());
        request
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    let io = TokioIo::new(upstream);
    let (response, driver) = if h2 {
        let (mut sender, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
            .await
            .map_err(io::Error::other)?;
        let driver = Driver(tokio::spawn(timeout_at(deadline, conn)).abort_handle());
        (sender.send_request(request).await, driver)
    } else {
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(io::Error::other)?;
        let driver = Driver(tokio::spawn(timeout_at(deadline, conn)).abort_handle());
        (sender.send_request(request).await, driver)
    };
    let mut response = response.map_err(io::Error::other)?;
    if response.status() == hyper::StatusCode::SWITCHING_PROTOCOLS {
        return Err(io::Error::other("upstream protocol upgrade rejected"));
    }
    strip_hop_headers(response.headers_mut())?;
    Ok(response.map(|body| {
        // Tie the upstream driver to the downstream stream, including reset/cancellation.
        http_body_util::BodyStream::new(body)
            .map_frame(move |frame| {
                let _keep_alive = (&driver, &permit);
                frame
            })
            .map_err(io::Error::other)
            .boxed_unsync()
    }))
}

struct Driver(tokio::task::AbortHandle);

impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}
