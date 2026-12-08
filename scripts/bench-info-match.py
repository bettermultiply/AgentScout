#!/usr/bin/env python3
"""Benchmark filter_novel_readonly on large read entries with notification summaries."""

import pathlib
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent / "policy_lib"))
from ascout_policy.info_match import filter_novel_readonly


def run_benchmark(n_lines: int, iterations: int = 5) -> float:
    body = "\n".join(f"line_{i}: some code content {i}" for i in range(n_lines))
    notice = "Cropped summary:\n" + "\n".join(
        f"line_{i}: some code content {i}" for i in range(0, n_lines, 2)
    )
    authority = [
        {
            "tool_name": "read",
            "arguments": {"path": "src/big.rs", "offset": 1, "limit": n_lines},
            "result": {"content": [{"type": "text", "text": body}]},
            "notification": notice,
            "status": "succeeded",
        }
    ]
    candidate = [
        {
            "tool_name": "read",
            "arguments": {"path": "src/big.rs", "offset": 1, "limit": n_lines},
            "result": {"content": [{"type": "text", "text": body}]},
            "status": "succeeded",
        }
    ]
    start = time.perf_counter()
    for _ in range(iterations):
        novel = filter_novel_readonly(candidate, authority)
        assert len(novel) == 1
    return (time.perf_counter() - start) * 1000.0 / iterations


if __name__ == "__main__":
    for n in (2000, 5000, 10000):
        ms = run_benchmark(n)
        print(f"filter_novel_readonly n={n}: {ms:.2f} ms/call")
