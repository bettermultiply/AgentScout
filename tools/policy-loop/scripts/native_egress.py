"""Fail-closed outbound tool-network isolation for native Pi runs.

Installs a per-UID kernel firewall blocking all non-loopback egress for the
unprivileged agent user (nobody) while exposing a root-owned loopback reverse
proxy pinned strictly to the active model provider's resolved upstream baseUrl.
"""
from dataclasses import dataclass
import http.client
import http.server
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import threading
import urllib.parse

NFT_TABLE = 'ascout_native_egress'
HOP_BY_HOP_HEADERS = frozenset({
    'connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization',
    'te', 'trailers', 'transfer-encoding', 'upgrade', 'proxy-connection', 'expect',
})
REDIRECT_STATUSES = frozenset({301, 302, 303, 307, 308})
PROXY_METHODS = ('GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD', 'OPTIONS')


@dataclass(frozen=True)
class UpstreamTarget:
    scheme: str
    hostname: str
    port: int
    raw_path: str
    base_path: str
    host_header: str


def _format_host(hostname, port, scheme):
    formatted = f'[{hostname}]' if ':' in hostname else hostname
    default_port = 443 if scheme == 'https' else 80
    return formatted if port == default_port else f'{formatted}:{port}'


def parse_upstream_base_url(raw_url):
    if not isinstance(raw_url, str) or not raw_url.strip():
        raise ValueError('upstream baseUrl must be a non-empty string')
    parsed = urllib.parse.urlsplit(raw_url.strip())
    scheme = parsed.scheme.lower()
    if scheme not in ('http', 'https') or not parsed.hostname:
        raise ValueError(f'unsupported upstream baseUrl: {raw_url!r}')
    if parsed.username is not None or parsed.password is not None:
        raise ValueError(f'upstream baseUrl must not embed credentials: {raw_url!r}')
    if parsed.query or parsed.fragment:
        raise ValueError(f'upstream baseUrl must not contain query or fragment: {raw_url!r}')
    port = parsed.port or (443 if scheme == 'https' else 80)
    raw_path = parsed.path
    if raw_path and not raw_path.startswith('/'):
        raise ValueError(f'upstream baseUrl path must be absolute: {raw_url!r}')
    if '..' in raw_path.split('/') or '..' in urllib.parse.unquote(raw_path).split('/'):
        raise ValueError(f'upstream baseUrl path must not contain traversal segments: {raw_url!r}')
    base_path = raw_path.rstrip('/')
    host_header = _format_host(parsed.hostname, port, scheme)
    return UpstreamTarget(scheme=scheme, hostname=parsed.hostname, port=port,
                          raw_path=raw_path, base_path=base_path, host_header=host_header)


def build_proxy_base_url(upstream_base_url, port):
    target = parse_upstream_base_url(upstream_base_url)
    return f'http://127.0.0.1:{port}{target.raw_path}'


def _path_allowed(raw_target, base_path):
    if not raw_target.startswith('/') or raw_target.startswith('//'):
        return False
    split = urllib.parse.urlsplit(raw_target)
    if split.scheme or split.netloc:
        return False
    if '..' in split.path.split('/') or '..' in urllib.parse.unquote(split.path).split('/'):
        return False
    if not base_path:
        return True
    return split.path == base_path or split.path.startswith(base_path + '/')


def _read_chunked_body(rfile):
    chunks = []
    while True:
        line = rfile.readline()
        if not line:
            raise ValueError('unexpected EOF in chunked request body')
        size = int(line.split(b';', 1)[0].strip(), 16)
        if size < 0:
            raise ValueError('negative chunk size')
        if size == 0:
            while True:
                trailer = rfile.readline()
                if trailer in (b'', b'\r\n', b'\n'):
                    break
            break
        data = rfile.read(size)
        if len(data) != size:
            raise ValueError('truncated chunk in request body')
        if rfile.read(2) != b'\r\n':
            raise ValueError('malformed chunk terminator')
        chunks.append(data)
    return b''.join(chunks)


def _connection_hop_headers(headers):
    hop = set(HOP_BY_HOP_HEADERS)
    for name, value in headers:
        if name.lower() == 'connection':
            for token in value.split(','):
                token = token.strip().lower()
                if token:
                    hop.add(token)
    return hop


def _rewrite_same_origin_location(location, request_path, upstream, local_port):
    if not location:
        return None
    base = f'{upstream.scheme}://{upstream.host_header}{request_path}'
    resolved = urllib.parse.urlsplit(urllib.parse.urljoin(base, location))
    scheme = resolved.scheme.lower()
    if scheme not in ('http', 'https') or not resolved.hostname:
        return None
    resolved_port = resolved.port or (443 if scheme == 'https' else 80)
    if (scheme, resolved.hostname.lower(), resolved_port) != (
            upstream.scheme, upstream.hostname.lower(), upstream.port):
        return None
    candidate_path = resolved.path or '/'
    if not _path_allowed(candidate_path, upstream.base_path):
        return None
    suffix = f'{candidate_path}?{resolved.query}' if resolved.query else candidate_path
    return f'http://127.0.0.1:{local_port}{suffix}'


class _ProxyHTTPServer(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, server_address, handler_cls, upstream, upstream_timeout, ssl_context):
        self.upstream = upstream
        self.upstream_timeout = upstream_timeout
        self.ssl_context = ssl_context
        super().__init__(server_address, handler_cls)


class _PinnedProxyHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, format, *args):  # noqa: A002 - match BaseHTTPRequestHandler signature
        # Never emit request lines or headers to stderr.
        return

    def _send_error_body(self, status, message):
        payload = (message + '\n').encode('utf-8')
        self.send_response(status)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Content-Length', str(len(payload)))
        self.send_header('Connection', 'close')
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(payload)
            self.wfile.flush()
        self.close_connection = True

    def do_CONNECT(self):
        self._send_error_body(405, 'CONNECT tunneling is forbidden')

    def _forward(self):
        self.close_connection = True
        upstream = self.server.upstream
        if not _path_allowed(self.path, upstream.base_path):
            self._send_error_body(403, 'request target outside pinned upstream baseUrl')
            return

        req_headers = list(self.headers.items())
        try:
            transfer_encodings = [v.lower() for k, v in req_headers if k.lower() == 'transfer-encoding']
            if any('chunked' in value for value in transfer_encodings):
                body = _read_chunked_body(self.rfile)
            elif (raw_len := self.headers.get('Content-Length')) is not None:
                length = int(raw_len)
                if length < 0:
                    raise ValueError('negative Content-Length')
                body = self.rfile.read(length) if length else b''
                if len(body) != length:
                    raise ValueError('truncated request body')
            else:
                body = b''
        except ValueError as exc:
            self._send_error_body(400, f'invalid request body: {exc}')
            return

        hop = _connection_hop_headers(req_headers)
        fwd_headers = {}
        for name, value in req_headers:
            lower = name.lower()
            if lower in hop or lower in ('host', 'content-length'):
                continue
            fwd_headers[name] = value
        fwd_headers['Host'] = upstream.host_header
        fwd_headers['Connection'] = 'close'
        if body or self.command in ('POST', 'PUT', 'PATCH'):
            fwd_headers['Content-Length'] = str(len(body))

        if upstream.scheme == 'https':
            conn = http.client.HTTPSConnection(
                upstream.hostname, upstream.port,
                timeout=self.server.upstream_timeout,
                context=self.server.ssl_context,
            )
        else:
            conn = http.client.HTTPConnection(
                upstream.hostname, upstream.port,
                timeout=self.server.upstream_timeout,
            )
        headers_sent = False
        try:
            conn.request(self.command, self.path,
                         body=body if (body or self.command in ('POST', 'PUT', 'PATCH')) else None,
                         headers=fwd_headers)
            resp = conn.getresponse()
            resp_headers = resp.getheaders()

            rewritten_location = None
            if resp.status in REDIRECT_STATUSES:
                location = resp.getheader('Location')
                rewritten_location = _rewrite_same_origin_location(
                    location, self.path, upstream, self.server.server_port,
                )
                if rewritten_location is None:
                    self._send_error_body(502, 'blocked upstream redirect to disallowed target')
                    return

            resp_hop = _connection_hop_headers(resp_headers)
            no_body = self.command == 'HEAD' or resp.status in (204, 304) or 100 <= resp.status < 200
            is_chunked_upstream = any(
                k.lower() == 'transfer-encoding' and 'chunked' in v.lower()
                for k, v in resp_headers
            )
            content_length = None if is_chunked_upstream else resp.getheader('Content-Length')
            use_chunked = not no_body and content_length is None

            self.send_response(resp.status, resp.reason)
            for name, value in resp_headers:
                lower = name.lower()
                if lower in resp_hop:
                    continue
                if lower == 'content-length' and use_chunked:
                    continue
                if lower == 'location' and rewritten_location is not None:
                    self.send_header('Location', rewritten_location)
                    continue
                self.send_header(name, value)
            if use_chunked:
                self.send_header('Transfer-Encoding', 'chunked')
            self.send_header('Connection', 'close')
            self.end_headers()
            headers_sent = True

            if not no_body:
                while True:
                    chunk = resp.read1(8192)
                    if not chunk:
                        break
                    if use_chunked:
                        self.wfile.write(f'{len(chunk):x}\r\n'.encode('ascii') + chunk + b'\r\n')
                    else:
                        self.wfile.write(chunk)
                    self.wfile.flush()
                if use_chunked:
                    self.wfile.write(b'0\r\n\r\n')
                    self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            return
        except (OSError, http.client.HTTPException) as exc:
            if not headers_sent:
                self._send_error_body(502, f'upstream gateway error: {exc}')
        finally:
            conn.close()


for _method in PROXY_METHODS:
    setattr(_PinnedProxyHandler, f'do_{_method}', _PinnedProxyHandler._forward)


class UpstreamProxy:
    """Loopback reverse proxy pinned strictly to one upstream baseUrl."""

    def __init__(self, upstream_base_url, *, bind_host='127.0.0.1', upstream_timeout=600.0, ssl_context=None):
        if bind_host != '127.0.0.1':
            raise ValueError('UpstreamProxy must bind strictly to 127.0.0.1')
        self.upstream = parse_upstream_base_url(upstream_base_url)
        context = ssl_context if ssl_context is not None else ssl.create_default_context()
        self._server = _ProxyHTTPServer((bind_host, 0), _PinnedProxyHandler, self.upstream,
                                        upstream_timeout, context)
        self.port = self._server.server_address[1]
        self.proxy_base_url = build_proxy_base_url(upstream_base_url, self.port)
        self._thread = threading.Thread(target=self._server.serve_forever,
                                        kwargs={'poll_interval': 0.1}, daemon=True)
        self._closed = False
        self._thread.start()

    def close(self):
        if self._closed:
            return
        self._closed = True
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()
        return False


def firewall_commands(uid, *, which=shutil.which):
    if not isinstance(uid, int) or isinstance(uid, bool) or uid <= 0:
        raise ValueError(f'egress firewall requires a positive non-root UID, got {uid!r}')
    path = os.environ.get('PATH', '')
    search_path = os.pathsep.join(part for part in (path, '/usr/sbin', '/sbin') if part)
    if nft := which('nft', path=search_path):
        script = (
            f'table inet {NFT_TABLE} {{}}\n'
            f'delete table inet {NFT_TABLE}\n'
            f'table inet {NFT_TABLE} {{\n'
            '    chain output {\n'
            '        type filter hook output priority filter; policy accept;\n'
            f'        meta skuid {uid} oifname "lo" accept\n'
            f'        meta skuid {uid} reject with icmpx type admin-prohibited\n'
            '    }\n'
            '}\n'
        )
        return [([nft, '-f', '-'], script)]
    iptables = which('iptables', path=search_path)
    ip6tables = which('ip6tables', path=search_path)
    if iptables and ip6tables:
        return [
            ([iptables, '-I', 'OUTPUT', '1', '-m', 'owner', '--uid-owner', str(uid),
              '!', '-o', 'lo', '-j', 'REJECT', '--reject-with', 'icmp-admin-prohibited'], None),
            ([ip6tables, '-I', 'OUTPUT', '1', '-m', 'owner', '--uid-owner', str(uid),
              '!', '-o', 'lo', '-j', 'REJECT', '--reject-with', 'icmp6-adm-prohibited'], None),
        ]
    raise RuntimeError('cannot enforce native egress isolation: neither nft nor iptables+ip6tables is installed')


def install_egress_firewall(uid, *, which=shutil.which, run=subprocess.run):
    commands = firewall_commands(uid, which=which)
    for argv, stdin_text in commands:
        proc = run(argv, input=stdin_text.encode('utf-8') if stdin_text is not None else None,
                   capture_output=True, check=False)
        if proc.returncode != 0:
            detail = proc.stderr.decode(errors='replace').strip() if proc.stderr else ''
            raise RuntimeError(f'native egress firewall setup failed ({argv[0]} exit {proc.returncode}): {detail}')
    return commands


def rewrite_models_json(raw_text, provider, model_id, proxy_base_url):
    parse_upstream_base_url(proxy_base_url)
    if not provider:
        raise ValueError('provider must be non-empty')
    if raw_text is None or not raw_text.strip():
        data = {}
    else:
        data = json.loads(raw_text.lstrip('\ufeff'))
    if not isinstance(data, dict):
        raise ValueError('models.json root must be a JSON object')
    data = dict(data)
    providers = data.get('providers')
    if providers is None:
        providers = {}
    elif not isinstance(providers, dict):
        raise ValueError('models.json "providers" must be a JSON object')
    else:
        providers = dict(providers)
    existing = providers.get(provider)
    if existing is None:
        entry = {}
    elif isinstance(existing, dict):
        entry = dict(existing)
    else:
        raise ValueError(f'models.json provider {provider!r} must be a JSON object')
    entry['baseUrl'] = proxy_base_url
    if isinstance(entry.get('models'), list):
        rewritten_models = []
        for item in entry['models']:
            if isinstance(item, dict) and item.get('id') == model_id and 'baseUrl' in item:
                updated = dict(item)
                updated['baseUrl'] = proxy_base_url
                rewritten_models.append(updated)
            else:
                rewritten_models.append(item)
        entry['models'] = rewritten_models
    providers[provider] = entry
    data['providers'] = providers
    return json.dumps(data, indent=2) + '\n'


def rewrite_auth_json_base_url(raw_text, provider, proxy_base_url):
    if raw_text is None or not raw_text.strip():
        return None
    data = json.loads(raw_text.lstrip('\ufeff'))
    if not isinstance(data, dict):
        return None
    entry = data.get(provider)
    if not isinstance(entry, dict) or 'baseUrl' not in entry:
        return None
    updated = dict(data)
    updated_entry = dict(entry)
    updated_entry['baseUrl'] = proxy_base_url
    updated[provider] = updated_entry
    return json.dumps(updated, indent=2) + '\n'


def _auth_base_url(auth_path, provider):
    if not auth_path.is_file():
        return None
    data = json.loads(auth_path.read_text().lstrip('\ufeff'))
    if not isinstance(data, dict):
        return None
    entry = data.get(provider)
    if isinstance(entry, dict) and isinstance(entry.get('baseUrl'), str) and entry['baseUrl'].strip():
        return entry['baseUrl'].strip()
    return None


def resolve_pi_model_upstream(pi_dir, credentials_dir, model_spec, *, uid=None, gid=None, run=subprocess.run):
    pi_root = Path(pi_dir)
    credentials = Path(credentials_dir)
    resolver = pi_root / 'packages/coding-agent/src/experimental/source-resolver.ts'
    runtime_mod = pi_root / 'packages/coding-agent/src/core/model-runtime.ts'
    model_resolver_mod = pi_root / 'packages/coding-agent/src/core/model-resolver.ts'
    auth_path = credentials / 'auth.json'
    models_path = credentials / 'models.json'
    script = (
        f'import {{ ModelRuntime }} from {json.dumps(str(runtime_mod))};\n'
        f'import {{ resolveCliModel }} from {json.dumps(str(model_resolver_mod))};\n'
        'const [authPath, modelsPath, cliModel] = process.argv.slice(1);\n'
        'const runtime = await ModelRuntime.create({\n'
        '  authPath: authPath || undefined,\n'
        '  modelsPath: modelsPath || null,\n'
        '  modelNetworkEnabled: false,\n'
        '});\n'
        'const resolved = resolveCliModel({ cliModel, modelRuntime: runtime });\n'
        'if (resolved.error || !resolved.model) {\n'
        '  console.error(resolved.error || `Failed to resolve model: ${cliModel}`);\n'
        '  process.exit(1);\n'
        '}\n'
        'console.log(JSON.stringify({\n'
        '  provider: resolved.model.provider,\n'
        '  id: resolved.model.id,\n'
        '  baseUrl: resolved.model.baseUrl,\n'
        '}));\n'
    )
    argv = [
        'node', f'--import={resolver}', '-e', script, '--',
        str(auth_path) if auth_path.is_file() else '',
        str(models_path) if models_path.is_file() else '',
        model_spec,
    ]
    if uid is not None and gid is not None:
        argv = ['setpriv', '--reuid', str(uid), '--regid', str(gid), '--clear-groups', *argv]
    env = dict(os.environ, PI_CODING_AGENT_DIR=str(credentials))
    proc = run(argv, capture_output=True, check=False, env=env)
    if proc.returncode != 0:
        detail = proc.stderr.decode(errors='replace').strip() if proc.stderr else ''
        raise RuntimeError(f'failed to resolve Pi model {model_spec!r} (exit {proc.returncode}): {detail}')
    lines = [line for line in proc.stdout.decode('utf-8').splitlines() if line.strip()]
    if not lines:
        raise RuntimeError(f'Pi model resolver returned empty output for {model_spec!r}')
    info = json.loads(lines[-1])
    provider = info.get('provider')
    model_id = info.get('id')
    base_url = _auth_base_url(auth_path, provider) or info.get('baseUrl')
    if not provider or not model_id or not base_url:
        raise RuntimeError(f'incomplete Pi model resolution for {model_spec!r}: {info!r}')
    parse_upstream_base_url(base_url)
    return provider, model_id, base_url


def configure_credentials_proxy(credentials_dir, provider, model_id, proxy_base_url, uid, gid):
    credentials = Path(credentials_dir)
    models_path = credentials / 'models.json'
    raw_models = models_path.read_text() if models_path.is_file() else None
    models_path.write_text(rewrite_models_json(raw_models, provider, model_id, proxy_base_url))
    models_path.chmod(0o600)
    os.chown(models_path, uid, gid)

    auth_path = credentials / 'auth.json'
    if auth_path.is_file():
        updated_auth = rewrite_auth_json_base_url(auth_path.read_text(), provider, proxy_base_url)
        if updated_auth is not None:
            auth_path.write_text(updated_auth)
            auth_path.chmod(0o600)
            os.chown(auth_path, uid, gid)
