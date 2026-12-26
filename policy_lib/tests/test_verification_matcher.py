import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parents[1]))

from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY


WORKSPACE = "/tmp/project"
COMMAND = "pytest tests/test_sample.py"
OUTPUT = "============================== 1 passed in 0.01s ===============================\n"


def test_non_verbose_exact_run_is_reusable():
    plan = DEFAULT_REGISTRY.match(CachedRun(COMMAND, OUTPUT, 0), COMMAND, WORKSPACE)
    assert plan is not None
    assert plan.category == "exact"


def test_extra_unrelated_source_does_not_reduce_exact_match():
    source = CachedRun(COMMAND, OUTPUT, 0)
    single = DEFAULT_REGISTRY.match(source, COMMAND, WORKSPACE)
    combined = DEFAULT_REGISTRY.match((CachedRun("unrelated-check", "bad", 2), source), COMMAND, WORKSPACE)
    assert single is not None
    assert combined is not None
    assert combined.category == single.category == "exact"


def test_truncated_source_is_filtered_before_matching():
    source = CachedRun(COMMAND, OUTPUT, 0)
    plan = DEFAULT_REGISTRY.match((CachedRun(COMMAND, OUTPUT, 0, truncated=True), source), COMMAND, WORKSPACE)
    assert plan is not None
    assert plan.category == "exact"
