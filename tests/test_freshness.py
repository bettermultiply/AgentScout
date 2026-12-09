import runpy
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "policy_lib"))

from ascout_policy.freshness import (
    FRESH,
    TAINTED,
    UNKNOWN,
    evaluate_action_freshness,
)

CODING = runpy.run_path(str(ROOT / "assets/policy/coding/decisions.py"))


def make_action(action_id, tool_name, arguments, *, content="ok", exit_code=0,
                status="succeeded", started_at_ms=None, timestamp_ms=None):
    result = {"content": [{"type": "text", "text": content}], "is_error": status == "failed"}
    if tool_name == "bash":
        result["exit_code"] = exit_code
    entry = {
        "action_id": action_id,
        "tool_name": tool_name,
        "arguments": arguments,
        "status": status,
        "result": result,
    }
    if started_at_ms is not None:
        entry["started_at_ms"] = started_at_ms
    if timestamp_ms is not None:
        entry["timestamp_ms"] = timestamp_ms
    return entry


def dispose_coding(context, *, resolution="rejected", candidate=None):
    base_candidate = {
        "speculation_kind": "model_inference",
        "allow_promote": True,
        "branch": {"status": "finished", "execution_state": {"turn_active": False}},
    }
    if candidate:
        base_candidate.update(candidate)
    return CODING["dispose"](
        {
            "resolution": resolution,
            "context": {
                "workspace": "/workspace",
                "candidate": base_candidate,
                "candidate_proposal": {"provenance": {"label": "explore"}},
                **context,
            },
        },
        policy_config={"max_batch_chars": 24000},
        capabilities=None,
    )


def salvaged_ids(disposition):
    return [
        item["id"]
        for action in disposition.get("actions", [])
        if action.get("intent") in ("Salvage", "Yield")
        for item in action.get("results", [])
    ]


class FreshnessUnitTests(unittest.TestCase):
    def test_unavailable_when_reads_or_authority_writes_missing(self):
        actions = [make_action("a1", "read", {"path": "src/auth.py"})]
        self.assertFalse(evaluate_action_freshness(actions, {}).available)
        self.assertFalse(
            evaluate_action_freshness(actions, {"action_reads": {"by_action": [], "paths": [], "truncated": False}}).available
        )
        self.assertFalse(
            evaluate_action_freshness(
                actions,
                {
                    "action_reads": {"by_action": [], "paths": [], "truncated": False},
                    "authority_suffix": {"completed_actions": [], "active_actions": [], "truncated": False},
                },
            ).available
        )

    def test_unrelated_authority_edit_marks_candidate_fresh_and_coding_preserves_verification(self):
        auth_edit = make_action("e1", "edit", {"path": "README.md"}, timestamp_ms=200)
        cand_test = make_action(
            "c_test",
            "bash",
            {"command": "pytest tests/test_auth.py"},
            content="1 passed",
            exit_code=0,
            started_at_ms=100,
            timestamp_ms=150,
        )
        context = {
            "history": [auth_edit],
            "candidate_results": [cand_test],
            "action_reads": {
                "by_action": [
                    {
                        "action_id": "c_test",
                        "paths": ["/workspace/src/auth.py", "/workspace/tests/test_auth.py"],
                        "truncated": False,
                    }
                ],
                "paths": ["/workspace/src/auth.py", "/workspace/tests/test_auth.py"],
                "truncated": False,
            },
            "action_writes": {"by_action": [], "paths": [], "truncated": False},
            "authority_suffix": {
                "completed_actions": [],
                "active_actions": [],
                "truncated": False,
                "action_writes": {
                    "by_action": [{"action_id": "e1", "paths": ["/workspace/README.md"], "truncated": False}],
                    "paths": ["/workspace/README.md"],
                    "truncated": False,
                },
            },
        }
        report = evaluate_action_freshness([cand_test], context)
        self.assertTrue(report.available)
        self.assertEqual(report.status("c_test"), FRESH)

        disposition = dispose_coding(context)
        self.assertEqual(salvaged_ids(disposition), ["c_test"])

    def test_overlapping_authority_edit_taints_readonly_and_verification(self):
        auth_edit = make_action("e1", "edit", {"path": "src/auth.py"}, timestamp_ms=100)
        cand_read = make_action(
            "c_read", "read", {"path": "src/auth.py"}, content="def auth(): pass", started_at_ms=120
        )
        cand_test = make_action(
            "c_test",
            "bash",
            {"command": "pytest tests/test_auth.py"},
            content="1 passed",
            exit_code=0,
            started_at_ms=130,
        )
        context = {
            "history": [auth_edit],
            "candidate_results": [cand_read, cand_test],
            "action_reads": {
                "by_action": [
                    {"action_id": "c_read", "paths": ["/workspace/src/auth.py"], "truncated": False},
                    {
                        "action_id": "c_test",
                        "paths": ["/workspace/src/auth.py", "/workspace/tests/test_auth.py"],
                        "truncated": False,
                    },
                ],
                "paths": ["/workspace/src/auth.py", "/workspace/tests/test_auth.py"],
                "truncated": False,
            },
            "action_writes": {"by_action": [], "paths": [], "truncated": False},
            "authority_suffix": {
                "completed_actions": [],
                "active_actions": [],
                "truncated": False,
                "action_writes": {
                    "by_action": [{"action_id": "e1", "paths": ["/workspace/src/auth.py"], "truncated": False}],
                    "paths": ["/workspace/src/auth.py"],
                    "truncated": False,
                },
            },
        }
        report = evaluate_action_freshness([cand_read, cand_test], context)
        self.assertEqual(report.status("c_read"), TAINTED)
        self.assertEqual(report.status("c_test"), TAINTED)

        disposition = dispose_coding(context)
        self.assertEqual(salvaged_ids(disposition), [])

    def test_unchanged_overlaps_exempts_authority_file_overlap(self):
        auth_edit = make_action("e1", "edit", {"path": "src/auth.py"}, timestamp_ms=200)
        cand_read = make_action(
            "c_read", "read", {"path": "src/auth.py"}, content="def auth(): pass", started_at_ms=100
        )
        cand_test = make_action(
            "c_test",
            "bash",
            {"command": "pytest tests/test_auth.py"},
            content="1 passed",
            exit_code=0,
            started_at_ms=110,
        )
        context = {
            "history": [auth_edit],
            "candidate_results": [cand_read, cand_test],
            "action_reads": {
                "by_action": [
                    {"action_id": "c_read", "paths": ["/workspace/src/auth.py"], "truncated": False},
                    {"action_id": "c_test", "paths": ["/workspace/src/auth.py"], "truncated": False},
                ],
                "paths": ["/workspace/src/auth.py"],
                "truncated": False,
            },
            "action_writes": {"by_action": [], "paths": [], "truncated": False},
            "authority_suffix": {
                "completed_actions": [],
                "active_actions": [],
                "truncated": False,
                "action_writes": {
                    "by_action": [{"action_id": "e1", "paths": ["/workspace/src/auth.py"], "truncated": False}],
                    "paths": ["/workspace/src/auth.py"],
                    "truncated": False,
                },
            },
            "unchanged_overlaps": {
                "files": ["/workspace/src/auth.py"],
                "dirs": [],
            },
        }
        report = evaluate_action_freshness([cand_read, cand_test], context)
        self.assertEqual(report.status("c_read"), FRESH)
        self.assertEqual(report.status("c_test"), FRESH)

        disposition = dispose_coding(context)
        self.assertEqual(salvaged_ids(disposition), ["c_read", "c_test"])

    def test_dir_listings_and_collapsed_prefix_semantics(self):
        actions = [
            make_action("ls_unchanged", "bash", {"command": "ls /app/src"}),
            make_action("ls_changed", "bash", {"command": "ls /app/lib"}),
            make_action("ls_other", "bash", {"command": "ls /app"}),
            make_action("prefix_hit", "bash", {"command": "rg foo /app/pkg"}),
            make_action("prefix_miss", "bash", {"command": "rg foo /app/pkg2"}),
        ]
        context = {
            "action_reads": {
                "by_action": [
                    {"action_id": "ls_unchanged", "paths": [], "dir_listings": ["/app/src"], "truncated": False},
                    {"action_id": "ls_changed", "paths": [], "dir_listings": ["/app/lib"], "truncated": False},
                    # /app is grandparent of /app/src/a.py, NOT direct parent -> no conflict.
                    {"action_id": "ls_other", "paths": [], "dir_listings": ["/app"], "truncated": False},
                    {"action_id": "prefix_hit", "paths": ["/app/pkg/"], "truncated": False},
                    {"action_id": "prefix_miss", "paths": ["/app/pkg2/"], "truncated": False},
                ],
                "paths": ["/app/pkg/", "/app/pkg2/"],
                "dir_listings": ["/app", "/app/lib", "/app/src"],
                "truncated": False,
            },
            "authority_suffix": {
                "truncated": False,
                "action_writes": {
                    "by_action": [],
                    "paths": ["/app/src/existing.py", "/app/lib/new.py", "/app/pkg/deep/mod.py"],
                    "truncated": False,
                },
            },
            "unchanged_overlaps": {
                "files": [],
                "dirs": ["/app/src"],
            },
        }
        report = evaluate_action_freshness(actions, context)
        self.assertEqual(report.status("ls_unchanged"), FRESH)
        self.assertEqual(report.status("ls_changed"), TAINTED)
        self.assertEqual(report.status("ls_other"), FRESH)
        self.assertEqual(report.status("prefix_hit"), TAINTED)
        self.assertEqual(report.status("prefix_miss"), FRESH)

    def test_multi_step_taint_propagation_not_exempted_by_unchanged_overlaps(self):
        step1 = make_action("s1", "bash", {"command": "cp a.py b.py"}, started_at_ms=100)
        step2 = make_action("s2", "bash", {"command": "cat b.py"}, content="derived from stale a.py", started_at_ms=110)
        step3 = make_action("s3", "bash", {"command": "cat c.py"}, content="independent content", started_at_ms=120)
        context = {
            "history": [],
            "candidate_results": [step1, step2, step3],
            "action_reads": {
                "by_action": [
                    {"action_id": "s1", "paths": ["/workspace/a.py"], "truncated": False},
                    {"action_id": "s2", "paths": ["/workspace/b.py"], "truncated": False},
                    {"action_id": "s3", "paths": ["/workspace/c.py"], "truncated": False},
                ],
                "paths": ["/workspace/a.py", "/workspace/b.py", "/workspace/c.py"],
                "truncated": False,
            },
            "action_writes": {
                "by_action": [
                    {"action_id": "s1", "paths": ["/workspace/b.py"], "truncated": False},
                ],
                "paths": ["/workspace/b.py"],
                "truncated": False,
            },
            "authority_suffix": {
                "truncated": False,
                "action_writes": {
                    "by_action": [{"action_id": "auth1", "paths": ["/workspace/a.py"], "truncated": False}],
                    "paths": ["/workspace/a.py"],
                    "truncated": False,
                },
            },
            # Even if b.py appears in unchanged_overlaps, candidate's own tainted write must NOT be exempted.
            "unchanged_overlaps": {
                "files": ["/workspace/b.py"],
                "dirs": [],
            },
        }
        report = evaluate_action_freshness([step1, step2, step3], context)
        self.assertEqual(report.status("s1"), TAINTED)
        self.assertEqual(report.status("s2"), TAINTED)
        self.assertEqual(report.status("s3"), FRESH)

        disposition = dispose_coding(context)
        self.assertEqual(salvaged_ids(disposition), ["s3"])

    def test_truncated_candidate_write_propagates_taint_to_subsequent_actions(self):
        step1 = make_action("s1", "bash", {"command": "gen.sh"})
        step2 = make_action("s2", "read", {"path": "c.py"})
        context = {
            "action_reads": {
                "by_action": [
                    {"action_id": "s1", "paths": ["/workspace/a.py"], "truncated": False},
                    {"action_id": "s2", "paths": ["/workspace/c.py"], "truncated": False},
                ],
                "paths": ["/workspace/a.py", "/workspace/c.py"],
                "truncated": False,
            },
            "action_writes": {
                "by_action": [
                    {"action_id": "s1", "paths": [], "truncated": True},
                ],
                "paths": [],
                "truncated": True,
            },
            "authority_suffix": {
                "truncated": False,
                "action_writes": {
                    "by_action": [{"action_id": "auth1", "paths": ["/workspace/a.py"], "truncated": False}],
                    "paths": ["/workspace/a.py"],
                    "truncated": False,
                },
            },
        }
        report = evaluate_action_freshness([step1, step2], context)
        self.assertEqual(report.status("s1"), TAINTED)
        self.assertEqual(report.status("s2"), TAINTED)

    def test_truncation_short_circuit_and_fallback_in_coding_policy(self):
        # Case 1: Authority has NO writes -> truncated bash read still short-circuits to FRESH.
        cand_bash = make_action(
            "b1", "bash", {"command": "pytest tests/test_auth.py"}, content="1 passed", exit_code=0, started_at_ms=100
        )
        no_writes_ctx = {
            "action_reads": {
                "by_action": [{"action_id": "b1", "paths": [], "truncated": True}],
                "paths": [],
                "truncated": True,
            },
            "authority_suffix": {
                "truncated": False,
                "action_writes": {"by_action": [], "paths": [], "truncated": False},
            },
        }
        report = evaluate_action_freshness([cand_bash], no_writes_ctx)
        self.assertEqual(report.status("b1"), FRESH)

        # Case 2: Authority HAS writes + truncated bash -> UNKNOWN (falls back to timestamp rule),
        # while structured read in the same branch is still precisely judged.
        auth_edit = make_action("e1", "edit", {"path": "src/auth.py"}, timestamp_ms=200)
        old_test = make_action(
            "old_test",
            "bash",
            {"command": "pytest tests/test_old.py"},
            content="1 passed",
            exit_code=0,
            started_at_ms=100,
        )
        new_test = make_action(
            "new_test",
            "bash",
            {"command": "pytest tests/test_new.py"},
            content="1 passed",
            exit_code=0,
            started_at_ms=250,
        )
        stale_read = make_action(
            "stale_read", "read", {"path": "src/auth.py"}, content="old auth", started_at_ms=120
        )
        fresh_read = make_action(
            "fresh_read", "read", {"path": "src/util.py"}, content="util code", started_at_ms=130
        )
        mixed_ctx = {
            "history": [auth_edit],
            "candidate_results": [old_test, new_test, stale_read, fresh_read],
            "action_reads": {
                "by_action": [
                    {"action_id": "old_test", "paths": [], "truncated": True},
                    {"action_id": "new_test", "paths": [], "truncated": True},
                    {"action_id": "stale_read", "paths": ["/workspace/src/auth.py"], "truncated": False},
                    {"action_id": "fresh_read", "paths": ["/workspace/src/util.py"], "truncated": False},
                ],
                "paths": ["/workspace/src/auth.py", "/workspace/src/util.py"],
                "truncated": True,
            },
            "action_writes": {"by_action": [], "paths": [], "truncated": False},
            "authority_suffix": {
                "truncated": False,
                "action_writes": {
                    "by_action": [{"action_id": "e1", "paths": ["/workspace/src/auth.py"], "truncated": False}],
                    "paths": ["/workspace/src/auth.py"],
                    "truncated": False,
                },
            },
        }
        mixed_report = evaluate_action_freshness([old_test, new_test, stale_read, fresh_read], mixed_ctx)
        self.assertEqual(mixed_report.status("old_test"), UNKNOWN)
        self.assertEqual(mixed_report.status("new_test"), UNKNOWN)
        self.assertEqual(mixed_report.status("stale_read"), TAINTED)
        self.assertEqual(mixed_report.status("fresh_read"), FRESH)

        disposition = dispose_coding(mixed_ctx)
        # old_test rejected by timestamp fallback; new_test preserved by timestamp fallback;
        # stale_read blocked by freshness TAINTED; fresh_read preserved.
        self.assertEqual(salvaged_ids(disposition), ["fresh_read", "new_test"])


if __name__ == "__main__":
    unittest.main()
