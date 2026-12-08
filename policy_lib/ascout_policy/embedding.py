"""Small deterministic embeddings and backend-isolated similarity search."""
import functools
import hashlib
import heapq
import json
import math
import os
import re
import urllib.error
import urllib.request
from typing import TypedDict

_WORD_RE = re.compile(r"\w+")


class EmbeddingVector(TypedDict):
    backend: str
    vector: list[float]


@functools.lru_cache(maxsize=8192)
def _hash_feature(feature: str, dimensions: int) -> tuple[int, int]:
    digest = hashlib.sha256(feature.encode()).digest()
    slot = int.from_bytes(digest[:4], "little") % dimensions
    sign = 1 if digest[4] & 1 else -1
    return slot, sign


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
            dims = self.dimensions
            hash_feature = _hash_feature
            for text in texts:
                vector = [0.0] * dims
                lowered = text.lower()
                text_len = len(lowered)
                for feature in _WORD_RE.findall(lowered):
                    slot, sign = hash_feature(feature, dims)
                    vector[slot] += sign
                for n in (2, 3):
                    for i in range(max(0, text_len - n + 1)):
                        slot, sign = hash_feature("#" + lowered[i:i + n], dims)
                        vector[slot] += sign
                vectors.append(vector)
        return [{"backend": self.backend, "vector": _normalize(vector)} for vector in vectors]


def _normalize(vector):
    if not isinstance(vector, list) or not all(type(x) in (float, int) and math.isfinite(x) for x in vector):
        raise ValueError("vector must contain finite numbers")
    norm = math.hypot(*vector)
    if not norm:
        return [0.0 for _ in vector]
    if not math.isfinite(norm):
        scale = max(map(abs, vector), default=0)
        if scale:
            vector = [x / scale for x in vector]
            norm = math.hypot(*vector)
    return [x / norm for x in vector]


def _cosine_normalized(norm_a, raw_b):
    if len(norm_a) != len(raw_b):
        raise ValueError("vector dimensions differ")
    norm_b = math.hypot(*raw_b)
    if not norm_b or not all(type(x) in (float, int) and math.isfinite(x) for x in raw_b):
        if not isinstance(raw_b, list) or not all(type(x) in (float, int) and math.isfinite(x) for x in raw_b):
            raise ValueError("vector must contain finite numbers")
        return 0.0
    if not math.isfinite(norm_b):
        return math.fsum(x * y for x, y in zip(norm_a, _normalize(raw_b)))
    return math.fsum(x * y for x, y in zip(norm_a, raw_b)) / norm_b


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
    backend = query.get("backend")
    norm_query = _normalize(query["vector"])
    if k == 0:
        for item in candidates:
            if item.get("backend") == backend and len(item["vector"]) != len(norm_query):
                raise ValueError("vector dimensions differ")
        return []
    hits = [
        (_cosine_normalized(norm_query, item["vector"]), -idx, item)
        for idx, item in enumerate(candidates)
        if item.get("backend") == backend
    ]
    return [item for _, _, item in heapq.nlargest(k, hits)]
