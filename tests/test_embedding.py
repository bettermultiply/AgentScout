import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
import json

from policy_lib.ascout_policy.embedding import cosine_similarity, embed, top_k_search


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        rows = [{'index': i, 'embedding': [float(i + 1), 0]} for i, _ in enumerate(body['input'])]
        data = json.dumps({'data': rows}).encode()
        self.send_response(200); self.send_header('Content-Length', str(len(data))); self.end_headers(); self.wfile.write(data)
    def log_message(self, *args): pass


class EmbeddingTests(unittest.TestCase):
    def test_local_normalization_and_space_isolation(self):
        vector = embed(['local test'])[0]
        self.assertAlmostEqual(cosine_similarity(vector, vector), 1)
        other = {'backend': 'other:model', 'vector': vector['vector']}
        self.assertEqual(top_k_search(vector, [other, vector]), [vector])

    def test_openai_compatible_local_mock(self):
        server = HTTPServer(('127.0.0.1', 0), Handler)
        thread = Thread(target=server.serve_forever); thread.start()
        try:
            vectors = embed(['one', 'two'], backend='openai', base_url=f'http://127.0.0.1:{server.server_port}', model='mock')
            self.assertEqual([v['backend'] for v in vectors], ['openai:mock'] * 2)
            self.assertEqual(vectors[1]['vector'], [1.0, 0.0])
        finally:
            server.shutdown(); thread.join(); server.server_close()


if __name__ == '__main__': unittest.main()
