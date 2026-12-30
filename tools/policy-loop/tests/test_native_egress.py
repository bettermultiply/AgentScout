import http.client
import http.server
import json
import socket
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import native_egress as egress


class NativeEgressFirewallTest(unittest.TestCase):
    def test_prefers_nft_with_inet_table_and_uid_rules(self):
        which = lambda name, path=None: '/usr/sbin/nft' if name == 'nft' else None
        cmds = egress.firewall_commands(65534, which=which)
        self.assertEqual(len(cmds), 1)
        argv, stdin_text = cmds[0]
        self.assertEqual(argv, ['/usr/sbin/nft', '-f', '-'])
        self.assertIn('table inet ascout_native_egress', stdin_text)
        self.assertIn('meta skuid 65534 oifname "lo" accept', stdin_text)
        self.assertIn('meta skuid 65534 reject with icmpx type admin-prohibited', stdin_text)

    def test_falls_back_to_iptables_and_ip6tables(self):
        bins = {'iptables': '/usr/sbin/iptables', 'ip6tables': '/usr/sbin/ip6tables'}
        cmds = egress.firewall_commands(65534, which=lambda name, path=None: bins.get(name))
        self.assertEqual(len(cmds), 2)
        self.assertEqual(cmds[0][0][:8], ['/usr/sbin/iptables', '-I', 'OUTPUT', '1', '-m', 'owner', '--uid-owner', '65534'])
        self.assertEqual(cmds[1][0][:8], ['/usr/sbin/ip6tables', '-I', 'OUTPUT', '1', '-m', 'owner', '--uid-owner', '65534'])
        self.assertIn('!', cmds[0][0])
        self.assertIn('lo', cmds[0][0])

    def test_fails_closed_when_firewall_tools_missing_or_incomplete(self):
        for available in ({}, {'iptables': '/usr/sbin/iptables'}, {'ip6tables': '/usr/sbin/ip6tables'}):
            with self.subTest(available=available):
                with self.assertRaisesRegex(RuntimeError, 'cannot enforce native egress isolation'):
                    egress.firewall_commands(65534, which=lambda name, path=None: available.get(name))

    def test_fails_closed_on_root_uid_or_command_error(self):
        for bad_uid in (0, -1, True):
            with self.assertRaises(ValueError):
                egress.firewall_commands(bad_uid, which=lambda name, path=None: '/usr/sbin/nft')
        which = lambda name, path=None: '/usr/sbin/nft' if name == 'nft' else None
        failed = Mock(returncode=1, stderr=b'permission denied')
        with self.assertRaisesRegex(RuntimeError, 'permission denied'):
            egress.install_egress_firewall(65534, which=which, run=Mock(return_value=failed))


class ModelsJsonRewriteTest(unittest.TestCase):
    def test_creates_override_when_models_json_missing(self):
        proxy_url = egress.build_proxy_base_url('https://open.bigmodel.cn/api/coding/paas/v4', 43210)
        self.assertEqual(proxy_url, 'http://127.0.0.1:43210/api/coding/paas/v4')
        rewritten = json.loads(egress.rewrite_models_json(None, 'zai-coding-cn', 'glm-5.4', proxy_url))
        self.assertEqual(rewritten, {'providers': {'zai-coding-cn': {'baseUrl': proxy_url}}})

    def test_preserves_other_providers_and_rewrites_provider_and_model_base_url(self):
        raw = json.dumps({
            'providers': {
                'openai': {'baseUrl': 'https://api.openai.com/v1', 'headers': {'X-Test': '1'}},
                'deepseek': {
                    'baseUrl': 'https://api.teambuddy.dev/v1',
                    'api': 'openai-completions',
                    'models': [
                        {'id': 'deepseek-v4-1-flash', 'baseUrl': 'https://alt.teambuddy.dev/v1', 'reasoning': True},
                        {'id': 'other-model', 'baseUrl': 'https://keep.example/v1'},
                    ],
                },
            }
        })
        proxy_url = 'http://127.0.0.1:44444/v1'
        rewritten = json.loads(egress.rewrite_models_json(raw, 'deepseek', 'deepseek-v4-1-flash', proxy_url))
        self.assertEqual(rewritten['providers']['openai'], {'baseUrl': 'https://api.openai.com/v1', 'headers': {'X-Test': '1'}})
        ds = rewritten['providers']['deepseek']
        self.assertEqual(ds['baseUrl'], proxy_url)
        self.assertEqual(ds['api'], 'openai-completions')
        self.assertEqual(ds['models'][0]['baseUrl'], proxy_url)
        self.assertTrue(ds['models'][0]['reasoning'])
        self.assertEqual(ds['models'][1]['baseUrl'], 'https://keep.example/v1')

    def test_auth_json_base_url_rewrite_only_when_present(self):
        raw_plain = json.dumps({'zai-coding-cn': {'type': 'api_key', 'key': 'secret'}})
        self.assertIsNone(egress.rewrite_auth_json_base_url(raw_plain, 'zai-coding-cn', 'http://127.0.0.1:9999/v1'))
        raw_with_url = json.dumps({'custom': {'type': 'api_key', 'key': 'secret', 'baseUrl': 'https://up.example/v1'}})
        updated = json.loads(egress.rewrite_auth_json_base_url(raw_with_url, 'custom', 'http://127.0.0.1:9999/v1'))
        self.assertEqual(updated['custom']['baseUrl'], 'http://127.0.0.1:9999/v1')
        self.assertEqual(updated['custom']['key'], 'secret')


class UpstreamProxyTest(unittest.TestCase):
    def setUp(self):
        self.seen_requests = []
        self.sse_gate = threading.Event()
        self.redirect_target_hit = threading.Event()
        test = self

        class FakeUpstreamHandler(http.server.BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, *_args):
                return

            def _record(self):
                length = int(self.headers.get('Content-Length') or 0)
                body = self.rfile.read(length) if length else b''
                test.seen_requests.append((self.command, self.path, dict(self.headers.items()), body))
                return body

            def do_POST(self):
                body = self._record()
                if self.path == '/api/v1/stream?alt=sse':
                    self.send_response(200)
                    self.send_header('Content-Type', 'text/event-stream')
                    self.send_header('Transfer-Encoding', 'chunked')
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    c1 = b'data: chunk-1\n\n'
                    self.wfile.write(f'{len(c1):x}\r\n'.encode('ascii') + c1 + b'\r\n')
                    self.wfile.flush()
                    test.sse_gate.wait(5)
                    c2 = b'data: chunk-2:' + body + b'\n\n'
                    self.wfile.write(f'{len(c2):x}\r\n'.encode('ascii') + c2 + b'\r\n0\r\n\r\n')
                    self.wfile.flush()
                    return
                payload = json.dumps({'echo': body.decode('utf-8'), 'host': self.headers.get('Host')}).encode('utf-8')
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(payload)))
                self.send_header('Connection', 'close')
                self.end_headers()
                self.wfile.write(payload)

            def do_GET(self):
                self._record()
                if self.path == '/api/v1/redirect-cross':
                    self.send_response(302)
                    self.send_header('Location', f'http://127.0.0.1:{test.evil_server.server_address[1]}/steal')
                    self.send_header('Content-Length', '0')
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    return
                if self.path == '/api/v1/redirect-outside':
                    self.send_response(302)
                    self.send_header('Location', '/admin/secret')
                    self.send_header('Content-Length', '0')
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    return
                if self.path == '/api/v1/redirect-same':
                    self.send_response(307)
                    self.send_header('Location', f'http://127.0.0.1:{test.upstream.server_address[1]}/api/v1/final')
                    self.send_header('Content-Length', '0')
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    return
                payload = b'ok'
                self.send_response(200)
                self.send_header('Content-Length', str(len(payload)))
                self.send_header('Connection', 'close')
                self.end_headers()
                self.wfile.write(payload)

        class EvilHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                return

            def do_GET(self):
                test.redirect_target_hit.set()
                self.send_response(200)
                self.end_headers()

        self.upstream = http.server.ThreadingHTTPServer(('127.0.0.1', 0), FakeUpstreamHandler)
        self.upstream.daemon_threads = True
        self.evil_server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), EvilHandler)
        self.evil_server.daemon_threads = True
        threading.Thread(target=self.upstream.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True).start()
        threading.Thread(target=self.evil_server.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True).start()
        self.upstream_url = f'http://127.0.0.1:{self.upstream.server_address[1]}/api/v1'
        self.proxy = egress.UpstreamProxy(self.upstream_url)

    def tearDown(self):
        self.sse_gate.set()
        self.proxy.close()
        self.upstream.shutdown()
        self.upstream.server_close()
        self.evil_server.shutdown()
        self.evil_server.server_close()

    def test_streams_sse_incrementally_without_buffering(self):
        conn = http.client.HTTPConnection('127.0.0.1', self.proxy.port, timeout=5)
        try:
            conn.request('POST', '/api/v1/stream?alt=sse', body=b'hi',
                         headers={'Authorization': 'Bearer tok', 'Content-Type': 'application/json'})
            resp = conn.getresponse()
            self.assertEqual(resp.status, 200)
            self.assertEqual(resp.getheader('Content-Type'), 'text/event-stream')
            first = resp.read1(8192)
            self.assertEqual(first, b'data: chunk-1\n\n')
            # Only release second chunk AFTER verifying client already received first chunk.
            self.sse_gate.set()
            rest = resp.read()
            self.assertEqual(rest, b'data: chunk-2:hi\n\n')
        finally:
            conn.close()
        self.assertEqual(self.seen_requests[-1][2].get('Authorization'), 'Bearer tok')

    def test_pins_host_and_forwards_chunked_request_body(self):
        with socket.create_connection(('127.0.0.1', self.proxy.port), timeout=5) as sock:
            req = (
                'POST /api/v1/chat/completions HTTP/1.1\r\n'
                'Host: evil.example:9999\r\n'
                'Transfer-Encoding: chunked\r\n'
                'Content-Type: application/json\r\n'
                '\r\n'
                '5\r\nhello\r\n'
                '6\r\n world\r\n'
                '0\r\n\r\n'
            ).encode('ascii')
            sock.sendall(req)
            raw = b''
            while chunk := sock.recv(4096):
                raw += chunk
        header_block, _, body = raw.partition(b'\r\n\r\n')
        self.assertIn(b'200 OK', header_block)
        parsed = json.loads(body.decode('utf-8'))
        self.assertEqual(parsed['echo'], 'hello world')
        self.assertEqual(parsed['host'], f'127.0.0.1:{self.upstream.server_address[1]}')

    def test_blocks_open_proxy_traversal_connect_and_out_of_prefix_paths(self):
        bad_requests = [
            ('GET', 'http://evil.example/api/v1/chat', 403),
            ('GET', '//evil.example/api/v1/chat', 403),
            ('GET', '/other/path', 403),
            ('GET', '/api/v1evil/chat', 403),
            ('GET', '/api/v1/../secret', 403),
            ('GET', '/api/v1/%2e%2e/secret', 403),
            ('CONNECT', 'evil.example:443', 405),
        ]
        for method, target, expected in bad_requests:
            with self.subTest(method=method, target=target):
                with socket.create_connection(('127.0.0.1', self.proxy.port), timeout=5) as sock:
                    sock.sendall(f'{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n'.encode('ascii'))
                    first_line = sock.recv(4096).split(b'\r\n', 1)[0]
                self.assertIn(f' {expected} '.encode('ascii'), first_line)
        self.assertEqual(self.seen_requests, [])

    def test_blocks_cross_origin_and_out_of_prefix_redirects_without_following(self):
        for path in ('/api/v1/redirect-cross', '/api/v1/redirect-outside'):
            with self.subTest(path=path):
                conn = http.client.HTTPConnection('127.0.0.1', self.proxy.port, timeout=5)
                try:
                    conn.request('GET', path)
                    resp = conn.getresponse()
                    resp.read()
                    self.assertEqual(resp.status, 502)
                    self.assertIsNone(resp.getheader('Location'))
                finally:
                    conn.close()
        self.assertFalse(self.redirect_target_hit.is_set())

        conn = http.client.HTTPConnection('127.0.0.1', self.proxy.port, timeout=5)
        try:
            conn.request('GET', '/api/v1/redirect-same')
            resp = conn.getresponse()
            resp.read()
            self.assertEqual(resp.status, 307)
            self.assertEqual(resp.getheader('Location'), f'http://127.0.0.1:{self.proxy.port}/api/v1/final')
        finally:
            conn.close()

    def test_rejects_non_loopback_bind_host(self):
        with self.assertRaisesRegex(ValueError, '127.0.0.1'):
            egress.UpstreamProxy(self.upstream_url, bind_host='0.0.0.0')


if __name__ == '__main__':
    unittest.main()
