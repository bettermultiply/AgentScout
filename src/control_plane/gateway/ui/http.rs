use super::{Assets, CreateRunRequest, Request, RequestError, RunHost};
use crate::control_plane::history::{HistoryError, HistoryStore};
use crate::control_plane::ui_projection::UiProjection;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct Server {
    address: std::net::SocketAddr,
    stopped: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl Server {
    pub fn address(&self) -> std::net::SocketAddr {
        self.address
    }

    pub fn stop(&mut self) -> io::Result<()> {
        self.stopped.store(true, Ordering::Release);
        (self.wake)();
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| io::Error::other("UI listener panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub struct LoopbackAddress(SocketAddr);

impl FromStr for LoopbackAddress {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        let address: SocketAddr = value.parse().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Invalid Browser UI address {value:?}: {error}"),
            )
        })?;
        if !address.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Browser UI must bind a loopback address",
            ));
        }
        Ok(Self(address))
    }
}

pub fn start<H: RunHost + Clone + 'static>(
    address: LoopbackAddress,
    host: H,
    assets: Assets,
) -> io::Result<Server> {
    let listener = bind_loopback(address.0)?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    eprintln!("AScout browser UI: http://{address}");
    let stopped = Arc::new(AtomicBool::new(false));
    let worker_stopped = stopped.clone();
    let wake_host = host.clone();
    let worker = thread::Builder::new()
        .name("ui-listener".into())
        .spawn(move || {
            let mut workers: Vec<(TcpStream, JoinHandle<()>)> = Vec::new();
            let result = (|| -> io::Result<()> {
                while !worker_stopped.load(Ordering::Acquire) {
                    let mut index = 0;
                    while index < workers.len() {
                        if workers[index].1.is_finished() {
                            let (_, worker) = workers.swap_remove(index);
                            let _ = worker.join();
                        } else {
                            index += 1;
                        }
                    }
                    let (mut stream, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20));
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    let socket = stream.try_clone()?;
                    let run_host = host.clone();
                    let stopped = worker_stopped.clone();
                    let http_host = address.to_string();
                    let worker =
                        thread::Builder::new()
                            .name("ui-connection".into())
                            .spawn(move || {
                                let _ = serve(
                                    &mut stream,
                                    &run_host,
                                    &http_host,
                                    assets,
                                    &stopped,
                                );
                            })?;
                    workers.push((socket, worker));
                }
                Ok(())
            })();
            drop(listener);
            worker_stopped.store(true, Ordering::Release);
            host.wake_all_readers();
            for (socket, _) in &workers {
                let _ = socket.shutdown(std::net::Shutdown::Read);
            }
            for (_, worker) in workers {
                let _ = worker.join();
            }
            result
        })?;
    Ok(Server {
        address,
        stopped,
        wake: Arc::new(move || wake_host.wake_all_readers()),
        worker: Some(worker),
    })
}

fn bind_loopback(address: std::net::SocketAddr) -> io::Result<TcpListener> {
    match TcpListener::bind(address) {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse && address.port() != 0 => {
            for offset in 1..=20u16 {
                let Some(port) = address.port().checked_add(offset) else {
                    break;
                };
                let candidate = std::net::SocketAddr::new(address.ip(), port);
                if let Ok(listener) = TcpListener::bind(candidate) {
                    return Ok(listener);
                }
            }
            Err(error)
        }
        Err(error) => Err(error),
    }
}

struct ParsedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    bytes: Vec<u8>,
    header_end: usize,
}

impl ParsedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        let mut found = None;
        for (k, v) in &self.headers {
            if k == name {
                if found.is_some() {
                    return None;
                }
                found = Some(v.as_str());
            }
        }
        found
    }

    fn has_header(&self, name: &str) -> bool {
        self.headers.iter().any(|(k, _)| k == name)
    }
}

fn read_request(stream: &mut TcpStream) -> io::Result<Option<ParsedRequest>> {
    let mut bytes = Vec::new();
    loop {
        let mut buffer = [0; 4096];
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Ok(None);
        }
        bytes.extend_from_slice(&buffer[..count]);
        let mut header_buf = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut header_buf);
        match req.parse(&bytes) {
            Ok(httparse::Status::Complete(header_end)) => {
                let (Some(method), Some(path)) = (req.method, req.path) else {
                    reply(stream, "400 Bad Request", "text/plain", b"Malformed HTTP request")?;
                    return Ok(None);
                };
                let mut headers = Vec::with_capacity(req.headers.len());
                for h in req.headers {
                    let Ok(value) = std::str::from_utf8(h.value) else {
                        reply(stream, "400 Bad Request", "text/plain", b"Invalid header encoding")?;
                        return Ok(None);
                    };
                    headers.push((h.name.to_ascii_lowercase(), value.trim().to_owned()));
                }
                return Ok(Some(ParsedRequest {
                    method: method.to_owned(),
                    path: path.to_owned(),
                    headers,
                    bytes,
                    header_end,
                }));
            }
            Ok(httparse::Status::Partial) => {
                if bytes.len() > 16384 {
                    reply(
                        stream,
                        "413 Payload Too Large",
                        "text/plain",
                        b"Header too large",
                    )?;
                    return Ok(None);
                }
            }
            Err(_) => {
                reply(stream, "400 Bad Request", "text/plain", b"Malformed HTTP request")?;
                return Ok(None);
            }
        }
    }
}

fn serve<H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    http_host: &str,
    assets: Assets,
    stopped: &AtomicBool,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let Some(req) = read_request(stream)? else {
        return Ok(());
    };
    if req.header("host") != Some(http_host) {
        return reply(stream, "403 Forbidden", "text/plain", b"Invalid host");
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("HEAD", "/" | "/index.html") => reply_headers(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            assets.index_html.len(),
        ),
        ("GET", "/" | "/index.html" | "/map") => reply(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            assets.index_html,
        ),
        ("GET", path) if path.starts_with("/map?") => reply(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            assets.index_html,
        ),
        ("GET", "/assets/app.js") => reply(
            stream,
            "200 OK",
            "text/javascript; charset=utf-8",
            assets.app_js,
        ),
        ("GET", "/assets/app.css") => {
            reply(stream, "200 OK", "text/css; charset=utf-8", assets.app_css)
        }
        ("GET", "/favicon.svg") => reply(stream, "200 OK", "image/svg+xml", assets.favicon_svg),
        ("GET", "/api/policies") => reply_json_result(stream, run_host.list_policies()),
        ("GET", "/api/runs") => reply_json_result(stream, run_host.list_runs()),
        ("POST", "/api/runs") => serve_create_run(stream, run_host, http_host, req),
        ("POST", "/api/shutdown") => serve_shutdown_server(stream, run_host, http_host, req),
        ("GET", path) if path.starts_with("/api/runs/") => serve_run_get(
            stream,
            run_host,
            stopped,
            &path["/api/runs/".len()..],
            req.header("last-event-id"),
        ),
        ("POST", path) if path.starts_with("/api/runs/") && path.ends_with("/request") => {
            let segment = &path["/api/runs/".len()..path.len() - "/request".len()];
            let Some(run_id) = parse_run_id(stream, segment)? else {
                return Ok(());
            };
            serve_api_request(stream, run_host, &run_id, http_host, req)
        }
        _ => reply(stream, "404 Not Found", "text/plain", b"Not found"),
    }
}
fn parse_run_id(stream: &mut TcpStream, segment: &str) -> io::Result<Option<String>> {
    let Some(run_id) = decode_segment(segment) else {
        reply(stream, "400 Bad Request", "text/plain", b"Invalid run id")?;
        return Ok(None);
    };
    if let Err(error) = HistoryStore::validate_run_id(&run_id) {
        reply_history_error(stream, error)?;
        return Ok(None);
    }
    Ok(Some(run_id))
}

fn reply_json_result<T: serde::Serialize>(
    stream: &mut TcpStream,
    result: Result<T, HistoryError>,
) -> io::Result<()> {
    match result {
        Ok(value) => reply(stream, "200 OK", "application/json", &serde_json::to_vec(&value)?),
        Err(error) => reply_history_error(stream, error),
    }
}

fn serve_run_get<H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    stopped: &AtomicBool,
    rest_with_query: &str,
    last_event_id: Option<&str>,
) -> io::Result<()> {
    let (rest, query) = rest_with_query.split_once('?').unwrap_or((rest_with_query, ""));

    if let Some(run_segment) = rest.strip_suffix("/state-event-set") {
        let Some(run_id) = parse_run_id(stream, run_segment)? else { return Ok(()); };
        let task_id = if query.is_empty() {
            None
        } else if let Some(raw_task) = query.strip_prefix("task_id=") {
            let Some(decoded) = decode_segment(raw_task).filter(|v| !v.is_empty()) else {
                return reply(stream, "400 Bad Request", "text/plain", b"Invalid task_id");
            };
            Some(decoded)
        } else {
            return reply(stream, "400 Bad Request", "text/plain", b"Unsupported query parameter");
        };
        return reply_json_result(stream, run_host.state_event_set(&run_id, task_id.as_deref()));
    }

    if let Some(run_segment) = rest.strip_suffix("/events") {
        let Some(run_id) = parse_run_id(stream, run_segment)? else { return Ok(()); };
        let Some(reader) = run_host.live_projection(&run_id) else {
            return reply(stream, "409 Conflict", "text/plain", b"Run is not active");
        };
        return serve_observation_events(stream, &reader, stopped, query, last_event_id);
    }

    if let Some(run_segment) = rest.strip_suffix("/input-status") {
        if !query.is_empty() {
            return reply(stream, "400 Bad Request", "text/plain", b"Unexpected query");
        }
        let Some(run_id) = parse_run_id(stream, run_segment)? else { return Ok(()); };
        return reply_json_result(stream, run_host.input_status(&run_id));
    }

    if let Some(without_tail) = rest.strip_suffix("/conversation")
        && let Some((run_segment, branch_segment)) = without_tail.split_once("/branches/")
    {
        if !query.is_empty() {
            return reply(stream, "400 Bad Request", "text/plain", b"Unexpected query");
        }
        let Some(run_id) = parse_run_id(stream, run_segment)? else { return Ok(()); };
        let Some(branch_id) = decode_segment(branch_segment) else {
            return reply(stream, "400 Bad Request", "text/plain", b"Invalid Branch id");
        };
        return reply_json_result(stream, run_host.conversation(&run_id, &branch_id));
    }

    reply(stream, "404 Not Found", "text/plain", b"Not found")
}
fn serve_observation_events(
    stream: &mut TcpStream,
    reader: &UiProjection,
    stopped: &AtomicBool,
    query: &str,
    last_event_id: Option<&str>,
) -> io::Result<()> {
    let after = query.strip_prefix("after=");
    if !query.is_empty() && after.is_none() {
        return reply(
            stream,
            "400 Bad Request",
            "text/plain",
            b"Expected after sequence",
        );
    }
    let sequence = last_event_id.or(after).unwrap_or("0").parse::<u64>();
    let Ok(mut sequence) = sequence else {
        return reply(stream, "400 Bad Request", "text/plain", b"Invalid sequence");
    };
    if sequence > reader.sequence() {
        return reply(
            stream,
            "409 Conflict",
            "text/plain",
            b"Sequence ahead of this run; reload state event set",
        );
    }
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    )?;
    let reader = reader.clone();
    let mut warning_count = 0;
    loop {
        for warning in reader.warnings().into_iter().skip(warning_count) {
            writeln!(
                stream,
                "event: system-warning\ndata: {}\n",
                serde_json::to_string(&warning)?
            )?;
            warning_count += 1;
        }
        stream.flush()?;
        let events = reader
            .events_after_until(sequence, stopped)
            .map_err(io::Error::other)?;
        if stopped.load(Ordering::Acquire) && reader.connected() {
            return Ok(());
        }
        for event in events {
            sequence = event.sequence;
            writeln!(
                stream,
                "id: {sequence}\ndata: {}\n",
                serde_json::to_string(&event)?
            )?;
        }
        stream.write_all(b": keep-alive\n\n")?;
        stream.flush()?;
        if !reader.connected() && sequence == reader.sequence() {
            return Ok(());
        }
    }
}

fn read_json_body(
    stream: &mut TcpStream,
    http_host: &str,
    mut req: ParsedRequest,
) -> Result<Option<Vec<u8>>, io::Result<()>> {
    let origin = format!("http://{http_host}");
    if req.header("origin") != Some(origin.as_str())
        || req.header("content-type") != Some("application/json")
        || req.has_header("transfer-encoding")
    {
        return Err(reply(
            stream,
            "403 Forbidden",
            "text/plain",
            b"Same-origin JSON requests only",
        ));
    }
    let Some(length) = req
        .header("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n <= 65536)
    else {
        return Err(reply(
            stream,
            "413 Payload Too Large",
            "text/plain",
            b"Invalid body size",
        ));
    };
    while req.bytes.len() < req.header_end + length {
        let mut buffer = [0; 4096];
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(None),
            Ok(count) => req.bytes.extend_from_slice(&buffer[..count]),
            Err(error) => return Err(Err(error)),
        }
    }
    Ok(Some(req.bytes[req.header_end..req.header_end + length].to_vec()))
}

fn serve_create_run<H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    http_host: &str,
    req: ParsedRequest,
) -> io::Result<()> {
    let body = match read_json_body(stream, http_host, req) {
        Ok(Some(body)) => body,
        Ok(None) => return Ok(()),
        Err(result) => return result,
    };
    let request = if body.is_empty() {
        CreateRunRequest::default()
    } else {
        match serde_json::from_slice::<CreateRunRequest>(&body) {
            Ok(request) => request,
            Err(error) => {
                return reply(
                    stream,
                    "400 Bad Request",
                    "text/plain",
                    error.to_string().as_bytes(),
                );
            }
        }
    };
    match run_host.create_run(request) {
        Ok(run_id) => {
            let payload = serde_json::to_vec(&serde_json::json!({ "run_id": run_id }))?;
            reply(stream, "201 Created", "application/json", &payload)
        }
        Err(error) => reply_request_error(stream, error),
    }
}

fn serve_shutdown_server<H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    http_host: &str,
    req: ParsedRequest,
) -> io::Result<()> {
    match read_json_body(stream, http_host, req) {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(()),
        Err(result) => return result,
    }
    run_host.shutdown_server();
    reply(
        stream,
        "202 Accepted",
        "application/json",
        b"{\"shutting_down\":true}",
    )
}

fn serve_api_request<H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    run_id: &str,
    http_host: &str,
    req: ParsedRequest,
) -> io::Result<()> {
    let body = match read_json_body(stream, http_host, req) {
        Ok(Some(body)) => body,
        Ok(None) => return Ok(()),
        Err(result) => return result,
    };
    let request = serde_json::from_slice::<Request>(&body);
    match request {
        Ok(Request::Prompt { ref prompt }) if prompt.trim().is_empty() => {
            reply(stream, "400 Bad Request", "text/plain", b"Prompt is empty")
        }
        Ok(request) => match run_host.send_request(run_id, request) {
            Ok(resumed) => {
                let payload =
                    serde_json::to_vec(&serde_json::json!({"queued": true, "resumed": resumed}))?;
                reply(stream, "202 Accepted", "application/json", &payload)
            }
            Err(error) => reply_request_error(stream, error),
        },
        Err(error) => reply(
            stream,
            "400 Bad Request",
            "text/plain",
            error.to_string().as_bytes(),
        ),
    }
}

fn reply_history_error(stream: &mut TcpStream, error: HistoryError) -> io::Result<()> {
    match error {
        HistoryError::InvalidId(message) => {
            reply(stream, "400 Bad Request", "text/plain", message.as_bytes())
        }
        HistoryError::NotFound(message) => {
            reply(stream, "404 Not Found", "text/plain", message.as_bytes())
        }
        HistoryError::Io(error) => reply(
            stream,
            "500 Internal Server Error",
            "text/plain",
            error.to_string().as_bytes(),
        ),
    }
}

fn reply_request_error(stream: &mut TcpStream, error: RequestError) -> io::Result<()> {
    reply(stream, error.status(), "text/plain", error.message().as_bytes())
}

fn decode_segment(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::new();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = (bytes.next()? as char).to_digit(16)?;
            let low = (bytes.next()? as char).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

fn reply(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) -> io::Result<()> {
    reply_headers(stream, status, kind, body.len())?;
    stream.write_all(body)
}

fn reply_headers(stream: &mut TcpStream, status: &str, kind: &str, length: usize) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; object-src 'none'; frame-ancestors 'none'\r\nConnection: close\r\n\r\n"
    )
}
