"""Small deterministic embeddings and backend-isolated similarity search."""
import hashlib
import json
import math
import os
import re
import urllib.error
import urllib.request
from typing import TypedDict


class EmbeddingVector(TypedDict):
    backend: str
    vector: list[float]


class Embedder:
    def __init__(self, backend="local", **config):
        if backend == "local":
            self.dimensions = config.get("dimensions", 128)
            if type(self.dimensions) is not int or self.dimensions < 1:
                raise ValueError("dimensions must be a positive integer")
            self.backend = f"local:hash-v1:{self.dimensions}"
            self.url = None
        elif backend in ("openai", "openai_compatible"):
            self.model = config.get("model", "text-embedding-3-small")
            self.backend = "openai:" + self.model
            self.url = config.get("base_url", "https://api.openai.com/v1").rstrip("/") + "/embeddings"
            self.api_key = config.get("api_key") or os.environ.get(config.get("api_key_env", "OPENAI_API_KEY"))
            self.timeout = config.get("timeout_s", 30)
            self.dimensions = None
        else:
            raise ValueError("backend must be local or openai_compatible")

    def embed(self, texts):
        texts = [texts] if isinstance(texts, str) else list(texts)
        if any(not isinstance(text, str) for text in texts):
            raise TypeError("texts must contain strings")
        if not texts:
            return []
        if self.url is not None:
            body = json.dumps({"model": self.model, "input": texts}).encode()
            headers = {"Content-Type": "application/json"}
            if self.api_key:
                headers["Authorization"] = "Bearer " + self.api_key
            request = urllib.request.Request(self.url, body, headers)
            try:
                with urllib.request.urlopen(request, timeout=self.timeout) as response:
                    result = json.loads(response.read())
            except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as error:
                raise RuntimeError("embedding request failed: %s" % error) from error
            try:
                rows = sorted(result["data"], key=lambda row: row["index"])
                vectors = [row["embedding"] for row in rows]
                if ([row["index"] for row in rows] != list(range(len(texts)))
                        or any(type(row["index"]) is not int for row in rows)
                        or not vectors[0] or any(len(v) != len(vectors[0]) for v in vectors)):
                    raise ValueError
            except (KeyError, TypeError, ValueError) as error:
                raise ValueError("invalid embeddings response") from error
        else:
            vectors = []
            for text in texts:
                vector = [0.0] * self.dimensions
                text = text.lower()
                tokens = re.findall(r"\w+", text)
                features = tokens + ["#" + text[i:i + n] for n in (2, 3) for i in range(max(0, len(text) - n + 1))]
                for feature in features:
                    digest = hashlib.sha256(feature.encode()).digest()
                    slot = int.from_bytes(digest[:4], "little") % self.dimensions
                    vector[slot] += 1 if digest[4] & 1 else -1
                vectors.append(vector)
        return [{"backend": self.backend, "vector": _normalize(vector)} for vector in vectors]


def _normalize(vector):
    if not isinstance(vector, list) or not all(type(x) in (float, int) and math.isfinite(x) for x in vector):
        raise ValueError("vector must contain finite numbers")
    scale = max(map(abs, vector), default=0)
    if scale:
        vector = [x / scale for x in vector]
    norm = math.hypot(*vector)
    return [x / norm for x in vector] if norm else [0.0 for _ in vector]


def create_embedder(config=None):
    config = dict(config or {})
    return Embedder(config.pop("backend", "local"), **config)


def embed(texts, backend="local", **config):
    return create_embedder({"backend": backend, **config}).embed(texts)


def cosine_similarity(vec_a, vec_b):
    a, b = vec_a["vector"], vec_b["vector"]
    if len(a) != len(b):
        raise ValueError("vector dimensions differ")
    return math.fsum(x * y for x, y in zip(_normalize(a), _normalize(b)))


def top_k_search(query, candidates, k=5):
    if type(k) is not int or k < 0:
        raise ValueError("k must be a nonnegative integer")
    hits = [(cosine_similarity(query, item), item) for item in candidates
            if item.get("backend") == query.get("backend")]
    return [item for _, item in sorted(hits, key=lambda hit: -hit[0])[:k]]
