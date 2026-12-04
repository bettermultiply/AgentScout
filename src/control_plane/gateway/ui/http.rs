use super::{Assets, CreateRunRequest, Request, RequestError, RunHost};
use crate::control_plane::history::{HistoryError, HistoryStore};
use crate::control_plane::ui_projection::UiProjection;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct Server {
    stopped: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl Server {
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

pub fn start<H: RunHost + Clone + 'static>(
    address: &str,
    host: H,
    assets: Assets,
) -> io::Result<Server> {
    let address: std::net::SocketAddr = address
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if !address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Browser UI must bind a loopback address",
        ));
    }
    let listener = TcpListener::bind(address)?;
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
        stopped,
        wake: Arc::new(move || wake_host.wake_all_readers()),
        worker: Some(worker),
    })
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
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut buffer = [0; 4096];
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break index + 4;
        }
        if bytes.len() > 16384 {
            return reply(
                stream,
                "413 Payload Too Large",
                "text/plain",
                b"Header too large",
            );
        }
    };
    let header = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let mut lines = header.lines();
    let first = lines.next().unwrap_or("");
    let fields: Vec<_> = first.split_whitespace().collect();
    let headers: Vec<_> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim()))
        .collect();
    let get = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| *v);
    if get("host") != Some(http_host) {
        return reply(stream, "403 Forbidden", "text/plain", b"Invalid host");
    }

    match fields.as_slice() {
        ["GET", "/", _] | ["GET", "/index.html", _] | ["GET", "/map", _] => reply(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            assets.index_html,
        ),
        ["GET", path, _] if path.starts_with("/map?") => reply(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            assets.index_html,
        ),
        ["GET", "/assets/app.js", _] => reply(
            stream,
            "200 OK",
            "text/javascript; charset=utf-8",
            assets.app_js,
        ),
        ["GET", "/assets/app.css", _] => {
            reply(stream, "200 OK", "text/css; charset=utf-8", assets.app_css)
        }
        ["GET", "/favicon.svg", _] => reply(stream, "200 OK", "image/svg+xml", assets.favicon_svg),
        ["GET", "/api/runs", _] => match run_host.list_runs() {
            Ok(runs) => reply(
                stream,
                "200 OK",
                "application/json",
                &serde_json::to_vec(&runs)?,
            ),
            Err(error) => reply_history_error(stream, error),
        },
        ["POST", "/api/runs", _] => {
            serve_create_run(stream, run_host, http_host, get, bytes, header_end)
        }
        ["POST", "/api/shutdown", _] => {
            serve_shutdown_server(stream, run_host, http_host, get, bytes, header_end)
        }
        ["GET", path, _] if path.starts_with("/api/runs/") => serve_run_get(
            stream,
            run_host,
            stopped,
            &path["/api/runs/".len()..],
            get("last-event-id"),
        ),
        ["POST", path, _] if path.starts_with("/api/runs/") && path.ends_with("/request") => {
            let segment = &path["/api/runs/".len()..path.len() - "/request".len()];
            let Some(run_id) = decode_segment(segment) else {
                return reply(stream, "400 Bad Request", "text/plain", b"Invalid run id");
            };
            if let Err(error) = HistoryStore::validate_run_id(&run_id) {
                return reply_history_error(stream, error);
            }
            serve_api_request(
                stream,
                run_host,
                &run_id,
                http_host,
                get,
                bytes,
                header_end,
            )
        }
        _ => reply(stream, "404 Not Found", "text/plain", b"Not found"),
    }
}

fn serve_run_get<H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    stopped: &AtomicBool,
    rest_with_query: &str,
    last_event_id: Option<&str>,
) -> io::Result<()> {
    let (rest, query) = rest_with_query
        .split_once('?')
        .unwrap_or((rest_with_query, ""));

    if let Some(run_segment) = rest.strip_suffix("/state-event-set") {
        let Some(run_id) = decode_segment(run_segment) else {
            return reply(stream, "400 Bad Request", "text/plain", b"Invalid run id");
        };
        if let Err(error) = HistoryStore::validate_run_id(&run_id) {
            return reply_history_error(stream, error);
        }
        let task_id = if query.is_empty() {
            None
        } else if let Some(raw_task) = query.strip_prefix("task_id=") {
            let Some(decoded) = decode_segment(raw_task).filter(|v| !v.is_empty()) else {
                return reply(stream, "400 Bad Request", "text/plain", b"Invalid task_id");
            };
            Some(decoded)
        } else {
            return reply(
                stream,
                "400 Bad Request",
                "text/plain",
                b"Unsupported query parameter",
            );
        };
        return match run_host.state_event_set(&run_id, task_id.as_deref()) {
            Ok(set) => reply(
                stream,
                "200 OK",
                "application/json",
                &serde_json::to_vec(&set)?,
            ),
            Err(error) => reply_history_error(stream, error),
        };
    }

    if let Some(run_segment) = rest.strip_suffix("/events") {
        let Some(run_id) = decode_segment(run_segment) else {
            return reply(stream, "400 Bad Request", "text/plain", b"Invalid run id");
        };
        if let Err(error) = HistoryStore::validate_run_id(&run_id) {
            return reply_history_error(stream, error);
        }
        let Some(reader) = run_host.live_projection(&run_id) else {
            return reply(stream, "409 Conflict", "text/plain", b"Run is not active");
        };
        return serve_observation_events(stream, &reader, stopped, query, last_event_id);
    }

    if let Some(run_segment) = rest.strip_suffix("/input-status") {
        if !query.is_empty() {
            return reply(stream, "400 Bad Request", "text/plain", b"Unexpected query");
        }
        let Some(run_id) = decode_segment(run_segment) else {
            return reply(stream, "400 Bad Request", "text/plain", b"Invalid run id");
        };
        if let Err(error) = HistoryStore::validate_run_id(&run_id) {
            return reply_history_error(stream, error);
        }
        return match run_host.input_status(&run_id) {
            Ok(status) => reply(
                stream,
                "200 OK",
                "application/json",
                &serde_json::to_vec(&status)?,
            ),
            Err(error) => reply_history_error(stream, error),
        };
    }

    if let Some(without_tail) = rest.strip_suffix("/conversation")
        && let Some((run_segment, branch_segment)) = without_tail.split_once("/branches/")
    {
        if !query.is_empty() {
            return reply(stream, "400 Bad Request", "text/plain", b"Unexpected query");
        }
        let Some(run_id) = decode_segment(run_segment) else {
            return reply(stream, "400 Bad Request", "text/plain", b"Invalid run id");
        };
        if let Err(error) = HistoryStore::validate_run_id(&run_id) {
            return reply_history_error(stream, error);
        }
        let Some(branch_id) = decode_segment(branch_segment) else {
            return reply(
                stream,
                "400 Bad Request",
                "text/plain",
                b"Invalid Branch id",
            );
        };
        return match run_host.conversation(&run_id, &branch_id) {
            Ok(conversation) => reply(
                stream,
                "200 OK",
                "application/json",
                &serde_json::to_vec(&conversation)?,
            ),
            Err(error) => reply_history_error(stream, error),
        };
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

fn read_json_body<'a>(
    stream: &mut TcpStream,
    http_host: &str,
    get: impl Fn(&str) -> Option<&'a str>,
    mut bytes: Vec<u8>,
    header_end: usize,
) -> Result<Option<Vec<u8>>, io::Result<()>> {
    let origin = format!("http://{http_host}");
    if get("origin") != Some(origin.as_str())
        || get("content-type") != Some("application/json")
        || get("transfer-encoding").is_some()
    {
        return Err(reply(
            stream,
            "403 Forbidden",
            "text/plain",
            b"Same-origin JSON requests only",
        ));
    }
    let Some(length) = get("content-length")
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
    while bytes.len() < header_end + length {
        let mut buffer = [0; 4096];
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(None),
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(error) => return Err(Err(error)),
        }
    }
    Ok(Some(bytes[header_end..header_end + length].to_vec()))
}

fn serve_create_run<'a, H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    http_host: &str,
    get: impl Fn(&str) -> Option<&'a str>,
    bytes: Vec<u8>,
    header_end: usize,
) -> io::Result<()> {
    let body = match read_json_body(stream, http_host, get, bytes, header_end) {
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

fn serve_shutdown_server<'a, H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    http_host: &str,
    get: impl Fn(&str) -> Option<&'a str>,
    bytes: Vec<u8>,
    header_end: usize,
) -> io::Result<()> {
    match read_json_body(stream, http_host, get, bytes, header_end) {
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

fn serve_api_request<'a, H: RunHost>(
    stream: &mut TcpStream,
    run_host: &H,
    run_id: &str,
    http_host: &str,
    get: impl Fn(&str) -> Option<&'a str>,
    bytes: Vec<u8>,
    header_end: usize,
) -> io::Result<()> {
    let body = match read_json_body(stream, http_host, get, bytes, header_end) {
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
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; object-src 'none'; frame-ancestors 'none'\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::history::HistoryRunsResponse;
    use crate::control_plane::ledger::Ledger;
    use crate::control_plane::observation::StateEventSet;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Mutex;
    use tempfile::tempdir;

    #[derive(Clone)]
    struct StubHost {
        default_run: String,
        history: HistoryStore,
        projection: UiProjection,
        active_runs: Arc<Mutex<HashSet<String>>>,
        created_runs: Arc<Mutex<Vec<String>>>,
        shutdown_called: Arc<AtomicBool>,
    }

    impl RunHost for StubHost {
        fn list_runs(&self) -> Result<HistoryRunsResponse, HistoryError> {
            let mut list = self.history.list_runs()?;
            let active = self.active_runs.lock().unwrap();
            for run in &mut list.runs {
                run.active = active.contains(&run.run_id);
            }
            Ok(list)
        }
        fn create_run(&self, _request: CreateRunRequest) -> Result<String, RequestError> {
            let id = format!("run-new-{}", self.created_runs.lock().unwrap().len() + 1);
            self.created_runs.lock().unwrap().push(id.clone());
            self.active_runs.lock().unwrap().insert(id.clone());
            Ok(id)
        }
        fn live_projection(&self, run_id: &str) -> Option<UiProjection> {
            self.active_runs
                .lock()
                .unwrap()
                .contains(run_id)
                .then(|| self.projection.clone())
        }
        fn state_event_set(
            &self,
            run_id: &str,
            task_id: Option<&str>,
        ) -> Result<StateEventSet, HistoryError> {
            if run_id == self.default_run && task_id.is_none() {
                return Ok(self.projection.state_event_set());
            }
            self.history.state_event_set(run_id, task_id)
        }
        fn conversation(&self, run_id: &str, branch_id: &str) -> Result<Value, HistoryError> {
            if run_id == self.default_run && branch_id == "live-auth" {
                return Ok(json!({
                    "inherited": [],
                    "messages": [{"role": "user", "content": "live hello"}],
                    "streaming": "",
                    "role": "authority",
                    "status": "running",
                }));
            }
            let conv = self.history.conversation(run_id, branch_id)?;
            Ok(serde_json::to_value(conv).unwrap())
        }
        fn input_status(&self, _run_id: &str) -> Result<Value, HistoryError> {
            Ok(json!({"sequence": 0, "ready": true, "error": null}))
        }
        fn send_request(&self, run_id: &str, request: Request) -> Result<bool, RequestError> {
            let mut active = self.active_runs.lock().unwrap();
            if active.contains(run_id) {
                return Ok(false);
            }
            if matches!(request, Request::Prompt { .. }) {
                active.insert(run_id.to_owned());
                return Ok(true);
            }
            Err(RequestError::Conflict("Run is not active".into()))
        }
        fn shutdown_server(&self) {
            self.shutdown_called.store(true, Ordering::Release);
        }
        fn wake_all_readers(&self) {
            self.projection.wake_readers();
        }
    }

    fn http_request(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (String, String) {
        let mut stream = TcpStream::connect(addr).unwrap();
        if let Some(body) = body {
            write!(
                stream,
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        } else {
            write!(
                stream,
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, resp_body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.lines().next().unwrap().to_owned();
        (status, resp_body.to_owned())
    }

    #[test]
    fn serves_unified_runs_create_resume_and_shutdown() {
        let root = tempdir().unwrap();
        let live_dir = root.path().join("run-live");
        let past_dir = root.path().join("run-past");
        fs::create_dir_all(&live_dir).unwrap();
        fs::create_dir_all(&past_dir).unwrap();

        fs::write(
            past_dir.join("session.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"type": "session", "id": "s1"}),
                json!({"type": "message", "id": "m1", "parentId": null, "message": {"role": "user", "content": "past question"}}),
            ),
        )
        .unwrap();
        fs::write(
            past_dir.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 1,
                        "timestamp_ms": 1_700_000_000_000u64,
                        "task_id": "t-past",
                        "event": "branch_created",
                        "branch_id": "auth-past",
                        "parent_branch_id": null,
                        "role": "authority",
                        "chance_id": null,
                        "speculation_kind": null,
                        "speculation_started_at_ms": null,
                    }
                }),
                json!({"message": "transcript", "branch_id": "auth-past", "session_entry_id": "m1", "role": "user"}),
            ),
        )
        .unwrap();

        let ledger = Ledger::open(&live_dir.join("events.jsonl")).unwrap();
        let projection = UiProjection::new(ledger.reader());
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let host = StubHost {
            default_run: "run-live".into(),
            history: HistoryStore::new(root.path().to_path_buf(), "run-live".into()),
            projection,
            active_runs: Arc::new(Mutex::new(HashSet::from(["run-live".into()]))),
            created_runs: Default::default(),
            shutdown_called: shutdown_called.clone(),
        };
        let assets = Assets {
            index_html: b"",
            app_js: b"",
            app_css: b"",
            favicon_svg: b"",
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let mut server = start(&addr.to_string(), host, assets).unwrap();

        let (status, body) = http_request(addr, "GET", "/api/runs", None);
        assert!(status.contains("200 OK"), "{status}: {body}");
        let runs: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(runs["default_run_id"], "run-live");
        assert_eq!(runs["runs"].as_array().unwrap().len(), 2);

        let (status, body) = http_request(addr, "POST", "/api/runs", Some("{}"));
        assert!(status.contains("201 Created"), "{status}: {body}");
        let created: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["run_id"], "run-new-1");

        let (status, body) = http_request(
            addr,
            "GET",
            "/api/runs/run-past/state-event-set?task_id=t-past",
            None,
        );
        assert!(status.contains("200 OK"), "{status}: {body}");
        let set: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(set["sequence"], 1);

        let (status, body) = http_request(
            addr,
            "GET",
            "/api/runs/run-past/branches/auth-past/conversation",
            None,
        );
        assert!(status.contains("200 OK"), "{status}: {body}");
        let conv: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(conv["messages"][0]["content"], "past question");

        let (status, _) = http_request(
            addr,
            "POST",
            "/api/runs/run-past/request",
            Some(r#"{"action":"interrupt"}"#),
        );
        assert!(status.contains("409 Conflict"), "{status}");

        let (status, body) = http_request(
            addr,
            "POST",
            "/api/runs/run-past/request",
            Some(r#"{"action":"prompt","prompt":"continue please"}"#),
        );
        assert!(status.contains("202 Accepted"), "{status}: {body}");
        let queued: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(queued["queued"], true);
        assert_eq!(queued["resumed"], true);

        // Legacy routes are removed
        let (status, _) = http_request(addr, "GET", "/api/observation/state-event-set", None);
        assert!(status.contains("404 Not Found"), "{status}");

        let (status, _) = http_request(addr, "GET", "/api/runs/..%2Fescape/state-event-set", None);
        assert!(status.contains("400 Bad Request"), "{status}");

        let (status, _) = http_request(addr, "POST", "/api/shutdown", Some("{}"));
        assert!(status.contains("202 Accepted"), "{status}");
        assert!(shutdown_called.load(Ordering::Acquire));

        server.stop().unwrap();
    }
}
