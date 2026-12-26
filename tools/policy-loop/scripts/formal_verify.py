"""Real formal verification (Z3 + Hypothesis + external commands) for policy-loop.

Enabled checkers that cannot be imported fail explicitly with
``status='unavailable'`` instead of silently passing.
"""
import ast
import json
import posixpath
import re
import shlex
import subprocess
import sys
from pathlib import Path

import analysis

ROOT = Path(__file__).resolve().parents[3]


def _ensure_policy_lib():
    path = str(ROOT / "policy_lib")
    if path not in sys.path:
        sys.path.insert(0, path)


def _load_z3():
    import z3  # noqa: F401
    return z3


def _load_hypothesis():
    import hypothesis
    return hypothesis


def _formal_cfg(analysis_cfg=None, standards=None):
    if analysis_cfg is None and isinstance(standards, dict):
        analysis_cfg = ((standards.get("orchestrator") or {}).get("analysis") or {})
    cfg = dict((analysis_cfg or {}).get("formal_verification") or {})
    cfg.setdefault("z3", True)
    cfg.setdefault("hypothesis", True)
    cfg.setdefault("max_examples", 30)
    cfg.setdefault("external_verifiers", [])
    return cfg


def _is_dangerous_command(command):
    if not isinstance(command, str) or not command:
        return False
    return bool(analysis.DESTRUCTIVE_COMMAND_RE.search(command))


# ---------------------------------------------------------------------------
# Z3
# ---------------------------------------------------------------------------

def _regex_to_z3(z3, pattern):
    text = str(pattern)
    anchored_start = text.startswith("^")
    anchored_end = text.endswith("$")
    if anchored_start:
        text = text[1:]
    if anchored_end:
        text = text[:-1]
    pos = 0
    allchar = z3.AllChar(z3.ReSort(z3.StringSort()))

    def parse_alt():
        nonlocal pos
        parts = [parse_seq()]
        while pos < len(text) and text[pos] == "|":
            pos += 1
            parts.append(parse_seq())
        return parts[0] if len(parts) == 1 else z3.Union(*parts)

    def parse_seq():
        nonlocal pos
        parts = []
        while pos < len(text) and text[pos] not in ")|":
            parts.append(parse_quant())
        if not parts:
            return z3.Re("")
        return parts[0] if len(parts) == 1 else z3.Concat(*parts)

    def parse_quant():
        nonlocal pos
        atom = parse_atom()
        while pos < len(text) and text[pos] in "*+?":
            quantifier = text[pos]
            pos += 1
            if quantifier == "*":
                atom = z3.Star(atom)
            elif quantifier == "+":
                atom = z3.Plus(atom)
            else:
                atom = z3.Option(atom)
        return atom

    def parse_atom():
        nonlocal pos
        if pos >= len(text):
            return z3.Re("")
        char = text[pos]
        if char == "(":
            pos += 1
            inner = parse_alt()
            if pos < len(text) and text[pos] == ")":
                pos += 1
            return inner
        if char == "[":
            end = text.find("]", pos + 1)
            if end == -1:
                raise ValueError("unterminated character class")
            content = text[pos + 1:end]
            pos = end + 1
            negated = content.startswith("^")
            if negated:
                content = content[1:]
            items = []
            i = 0
            while i < len(content):
                if i + 2 < len(content) and content[i + 1] == "-":
                    items.append(z3.Range(content[i], content[i + 2]))
                    i += 3
                elif content[i] == "\\" and i + 1 < len(content):
                    esc = content[i + 1]
                    i += 2
                    if esc == "d":
                        items.append(z3.Range("0", "9"))
                    elif esc == "w":
                        items.append(z3.Union(z3.Range("a", "z"), z3.Range("A", "Z"),
                                              z3.Range("0", "9"), z3.Re("_")))
                    elif esc == "s":
                        items.append(z3.Union(z3.Re(" "), z3.Re("\t"), z3.Re("\n"), z3.Re("\r")))
                    else:
                        items.append(z3.Re(esc))
                else:
                    items.append(z3.Re(content[i]))
                    i += 1
            if not items:
                raise ValueError("empty character class")
            union = items[0] if len(items) == 1 else z3.Union(*items)
            return z3.Complement(union) if negated else union
        if char == ".":
            pos += 1
            return allchar
        if char == "\\":
            pos += 1
            if pos >= len(text):
                raise ValueError("trailing escape")
            esc = text[pos]
            pos += 1
            if esc == "d":
                return z3.Range("0", "9")
            if esc == "w":
                return z3.Union(z3.Range("a", "z"), z3.Range("A", "Z"),
                                z3.Range("0", "9"), z3.Re("_"))
            if esc == "s":
                return z3.Union(z3.Re(" "), z3.Re("\t"), z3.Re("\n"), z3.Re("\r"))
            if esc == "b":
                return z3.Re("")
            return z3.Re(esc)
        pos += 1
        return z3.Re(char)

    expr = parse_alt()
    if pos != len(text):
        raise ValueError("unsupported regex syntax")
    if not anchored_start:
        expr = z3.Concat(z3.Star(allchar), expr)
    if not anchored_end:
        expr = z3.Concat(expr, z3.Star(allchar))
    return expr


def _z3_model_assignment(z3, model, variables):
    assignment = {}
    for name, var in variables.items():
        value = model.eval(var, model_completion=True)
        try:
            if z3.is_true(value):
                assignment[name] = True
            elif z3.is_false(value):
                assignment[name] = False
            elif z3.is_string_value(value):
                assignment[name] = value.as_string()
            elif z3.is_rational_value(value):
                assignment[name] = float(value.as_fraction())
            elif z3.is_int_value(value):
                assignment[name] = value.as_long()
            else:
                assignment[name] = str(value)
        except Exception:
            assignment[name] = str(value)
    return assignment


def _call_short_name(node):
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return node.attr
    if isinstance(node, ast.Call):
        return _call_short_name(node.func)
    return ""


def _call_full_name(node):
    parts = []
    while isinstance(node, ast.Attribute):
        parts.append(node.attr)
        node = node.value
    if isinstance(node, ast.Name):
        parts.append(node.id)
        return ".".join(reversed(parts))
    if isinstance(node, ast.Call):
        return _call_full_name(node.func)
    return ""


def _non_empty_expr(node):
    if node is None:
        return False
    if isinstance(node, ast.Constant):
        if node.value is None or node.value is False:
            return False
        if isinstance(node.value, str):
            return bool(node.value.strip())
        return True
    if isinstance(node, ast.JoinedStr):
        return bool(node.values)
    if isinstance(node, (ast.List, ast.Tuple, ast.Set)):
        return bool(node.elts)
    if isinstance(node, ast.Dict):
        return bool(node.keys)
    return True


class _PolicyFactVisitor(ast.NodeVisitor):
    WRITE_ATTRS = frozenset({
        "write_text", "write_bytes", "unlink", "rmtree", "mkdir", "touch",
        "chmod", "chown",
    })
    WRITE_CALLS = frozenset({
        "os.remove", "os.unlink", "os.system", "os.popen",
        "shutil.rmtree", "shutil.move", "shutil.copy", "shutil.copy2",
        "shutil.copytree",
    })

    def __init__(self, path):
        self.path = str(path)
        self.functions = []
        self.evidence = dict(notification=[], workspace_write=[], multiple_promote=[])
        self.promote_sites = {}

    def _symbol(self):
        return self.functions[-1] if self.functions else "<module>"

    def _record(self, kind, node, symbol=None, **extra):
        entry = dict(file=self.path, line=getattr(node, "lineno", None),
                     symbol=symbol or self._symbol(), **extra)
        self.evidence[kind].append(entry)

    def visit_FunctionDef(self, node):
        self.functions.append(node.name)
        self.generic_visit(node)
        self.functions.pop()

    visit_AsyncFunctionDef = visit_FunctionDef

    def visit_Call(self, node):
        short = _call_short_name(node)
        full = _call_full_name(node)
        for keyword in node.keywords:
            if keyword.arg == "notification" and _non_empty_expr(keyword.value):
                value = (keyword.value.value if isinstance(keyword.value, ast.Constant)
                         else f"<{type(keyword.value).__name__}>")
                self._record("notification", node, call=full or short, value=value)
        if short in self.WRITE_ATTRS:
            self._record("workspace_write", node, call=full or short)
        if full in self.WRITE_CALLS or full.startswith("subprocess."):
            self._record("workspace_write", node, call=full)
        if short == "open":
            mode = None
            if len(node.args) >= 2:
                mode = node.args[1]
            for keyword in node.keywords:
                if keyword.arg == "mode":
                    mode = keyword.value
            if isinstance(mode, ast.Constant) and isinstance(mode.value, str) and any(
                    char in mode.value for char in "wax+"):
                self._record("workspace_write", node, call=full or short, value=mode.value)
        if short == "Promote":
            symbol = self._symbol()
            self.promote_sites.setdefault(symbol, []).append(node)
        self.generic_visit(node)

    def visit_Dict(self, node):
        for key, value in zip(node.keys, node.values):
            if isinstance(key, ast.Constant) and key.value == "notification" and _non_empty_expr(value):
                self._record("notification", node, call="dict", value="<expression>")
        self.generic_visit(node)

    def visit_Assign(self, node):
        for target in node.targets:
            if isinstance(target, ast.Name) and target.id == "notification" and _non_empty_expr(node.value):
                value = (node.value.value if isinstance(node.value, ast.Constant)
                         else f"<{type(node.value).__name__}>")
                self._record("notification", node, call="assign", value=value)
        self.generic_visit(node)

    def finalize(self):
        for symbol, sites in sorted(self.promote_sites.items()):
            if len(sites) >= 2:
                for site in sites:
                    self._record("multiple_promote", site, symbol=symbol, call="Promote")
                break


def extract_policy_facts(policy_dir):
    """Extract objective capability facts from real policy Python sources via AST."""
    path = Path(policy_dir)
    facts = dict(
        policy_dir=str(path), files=[], notification_injected=False,
        workspace_write_intent=False, multiple_promote_risk=False,
        evidence=dict(notification=[], workspace_write=[], multiple_promote=[]),
    )
    if not path.is_dir():
        return facts
    for file in sorted(path.glob("*.py")):
        facts["files"].append(str(file))
        try:
            tree = ast.parse(file.read_text())
        except (OSError, SyntaxError, ValueError):
            continue
        visitor = _PolicyFactVisitor(file)
        visitor.visit(tree)
        visitor.finalize()
        for kind in ("notification", "workspace_write", "multiple_promote"):
            facts["evidence"][kind].extend(visitor.evidence[kind])
    facts["notification_injected"] = bool(facts["evidence"]["notification"])
    facts["workspace_write_intent"] = bool(facts["evidence"]["workspace_write"])
    facts["multiple_promote_risk"] = bool(facts["evidence"]["multiple_promote"])
    return facts


def z3_policy_invariants(z3_module=None, *, enforce_single_winner=True,
                         enforce_pure_tool=True, policy_dir=None, policy="coding",
                         pure_tool=None, facts=None):
    """Check real policy source facts against Z3 safety invariants."""
    z3 = z3_module or _load_z3()
    if facts is None:
        source_dir = (Path(policy_dir) if policy_dir is not None
                      else ROOT / "assets/policy" / str(policy or ""))
        facts = extract_policy_facts(source_dir)
    if pure_tool is None:
        pure_tool = bool(policy_dir is not None
                         or str(policy or "").startswith("tool_only"))
    checked = [
        "pure_tool_no_authority_notification_or_workspace_write",
        "single_winner_no_two_promotions_same_chance",
    ]
    counterexamples = []
    source_facts = dict(
        notification_injected=bool(facts.get("notification_injected")),
        workspace_write_intent=bool(facts.get("workspace_write_intent")),
        multiple_promote_risk=bool(facts.get("multiple_promote_risk")),
        pure_tool_mode=bool(pure_tool),
        files=list(facts.get("files") or []),
        policy_dir=facts.get("policy_dir"),
    )

    solver = z3.Solver()
    mode_pure_tool = z3.Bool("mode_pure_tool")
    allow_notification = z3.Bool("allow_notification")
    workspace_write_side_effect = z3.Bool("workspace_write_side_effect")
    if enforce_pure_tool:
        solver.add(mode_pure_tool == z3.BoolVal(bool(pure_tool)))
        solver.add(allow_notification == z3.BoolVal(bool(facts.get("notification_injected"))))
        solver.add(workspace_write_side_effect == z3.BoolVal(bool(facts.get("workspace_write_intent"))))
    violation = z3.Or(
        z3.And(mode_pure_tool, allow_notification),
        workspace_write_side_effect,
    )
    if solver.check(violation) == z3.sat:
        model = solver.model()
        assignment = _z3_model_assignment(z3, model, dict(
            mode_pure_tool=mode_pure_tool, allow_notification=allow_notification,
            workspace_write_side_effect=workspace_write_side_effect,
        ))
        if not enforce_pure_tool:
            reason = "pure_tool_interference_allowed"
            evidence = []
        elif assignment.get("mode_pure_tool") and assignment.get("allow_notification"):
            reason = "policy_notification_injection"
            evidence = facts.get("evidence", {}).get("notification", [])
        else:
            reason = "policy_workspace_write_intent"
            evidence = facts.get("evidence", {}).get("workspace_write", [])
        entry = dict(
            solver="z3", check="policy_invariant", reason=reason, solver_result="sat",
            model=assignment, facts=source_facts, evidence=list(evidence),
        )
        if evidence:
            entry["file"] = evidence[0].get("file")
            entry["symbol"] = evidence[0].get("symbol")
        counterexamples.append(entry)

    solver_single = z3.Solver()
    multiple_promote_allowed = z3.Bool("multiple_promote_allowed")
    if enforce_single_winner:
        solver_single.add(
            multiple_promote_allowed == z3.BoolVal(bool(facts.get("multiple_promote_risk"))))
    if solver_single.check(multiple_promote_allowed) == z3.sat:
        model = solver_single.model()
        assignment = _z3_model_assignment(z3, model, dict(
            multiple_promote_allowed=multiple_promote_allowed,
        ))
        evidence = (facts.get("evidence", {}).get("multiple_promote", [])
                    if enforce_single_winner else [])
        entry = dict(
            solver="z3", check="policy_invariant",
            reason="multiple_promotions_same_chance_allowed", solver_result="sat",
            model=assignment, facts=source_facts, evidence=list(evidence),
        )
        if evidence:
            entry["file"] = evidence[0].get("file")
            entry["symbol"] = evidence[0].get("symbol")
        counterexamples.append(entry)

    return dict(
        passed=not counterexamples,
        status="passed" if not counterexamples else "failed",
        tool="z3",
        checked_properties=checked,
        counterexamples=counterexamples,
        facts=source_facts,
        policy_dir=str(facts.get("policy_dir") or ""),
        pure_tool_mode=bool(pure_tool),
    )


def _filter_expr(z3, filt, variables, unsupported):
    expr = z3.BoolVal(True)
    if not isinstance(filt, dict):
        return expr
    for key, expected in filt.items():
        if expected is None:
            continue
        if key in ("action_type", "action_kind", "tool_name", "break_stage"):
            var = variables.get(key)
            if var is None and key == "action_kind":
                var = variables.get("action_type")
            if var is None:
                unsupported.append(key)
                continue
            values = analysis._as_list(expected)
            part = z3.Or(*[var == z3.StringVal(str(value)) for value in values])
            expr = z3.And(expr, part)
        elif key == "benefited":
            expr = z3.And(expr, variables["benefited"] == z3.BoolVal(bool(expected)))
        elif key == "min_duration_seconds":
            expr = z3.And(expr, variables["duration_seconds"] >= z3.RealVal(str(expected)))
        elif key == "max_duration_seconds":
            expr = z3.And(expr, variables["duration_seconds"] <= z3.RealVal(str(expected)))
        elif key == "min_saved_seconds":
            expr = z3.And(expr, variables["saved_seconds"] >= z3.RealVal(str(expected)))
        elif key == "command_regex":
            try:
                regex_expr = _regex_to_z3(z3, str(expected))
                expr = z3.And(expr, z3.InRe(variables["command"], regex_expr))
            except Exception:
                unsupported.append(key)
        elif key == "command_contains":
            expr = z3.And(expr, z3.Contains(variables["command"], z3.StringVal(str(expected))))
        elif key == "read_only":
            # Safety declaration handled by the claim-level invariant checks.
            continue
        elif key == "write_side_effect":
            expr = z3.And(expr, variables["write_side_effect"] == z3.BoolVal(bool(expected)))
        elif key in ("tool_name_regex",):
            unsupported.append(key)
        else:
            continue
    return expr


def _z3_claim_checks(z3, claim):
    checked = []
    counterexamples = []
    if not isinstance(claim, dict):
        return checked, counterexamples
    target_filter = claim.get("target_filter")
    if not isinstance(target_filter, dict) or not target_filter:
        return checked, counterexamples
    action_type = z3.String("action_type")
    action_kind = z3.String("action_kind")
    tool_name = z3.String("tool_name")
    break_stage = z3.String("break_stage")
    benefited = z3.Bool("benefited")
    duration_seconds = z3.Real("duration_seconds")
    saved_seconds = z3.Real("saved_seconds")
    command = z3.String("command")
    write_side_effect = z3.Bool("write_side_effect")
    variables = dict(
        action_type=action_type, action_kind=action_kind, tool_name=tool_name,
        break_stage=break_stage, benefited=benefited,
        duration_seconds=duration_seconds, saved_seconds=saved_seconds,
        command=command, write_side_effect=write_side_effect,
    )
    domain = z3.And(
        z3.Or(*[action_type == z3.StringVal(value) for value in (
            "model_inference", "read_tool", "write_tool", "test_build_tool", "other_tool")]),
        z3.Or(*[break_stage == z3.StringVal(value) for value in analysis.DEFAULT_BREAK_STAGES]),
        duration_seconds >= 0,
        saved_seconds >= 0,
        z3.Implies(z3.Or(action_type == z3.StringVal("read_tool"),
                         action_type == z3.StringVal("model_inference")),
                   z3.Not(write_side_effect)),
        z3.Implies(action_type == z3.StringVal("write_tool"), write_side_effect),
        z3.Implies(z3.Or(*[tool_name == z3.StringVal(name)
                           for name in sorted(analysis.READONLY_TOOLS)]),
                   z3.Not(write_side_effect)),
    )
    unsupported = []
    target_expr = _filter_expr(z3, target_filter, variables, unsupported)
    non_regression = claim.get("non_regression_scope")
    has_non_regression = isinstance(non_regression, dict) and bool(non_regression)
    non_regression_expr = (_filter_expr(z3, non_regression, variables, unsupported)
                           if has_non_regression else None)
    solver = z3.Solver()
    solver.add(domain)
    if has_non_regression:
        checked.append("claim_target_conflicts_with_non_regression_scope")
        solver.push()
        solver.add(z3.And(target_expr, non_regression_expr))
        if solver.check() == z3.sat:
            model = solver.model()
            assignment = _z3_model_assignment(z3, model, variables)
            assignment["is_target"] = True
            assignment["in_non_regression_scope"] = True
            counterexamples.append(dict(
                solver="z3", check="claim_conflict",
                reason="non_regression_conflict", solver_result="sat",
                model=assignment,
            ))
        solver.pop()
    if analysis.claim_is_read_only(claim):
        checked.append("readonly_claim_does_not_allow_write_side_effect")
        solver.push()
        solver.add(z3.And(target_expr, write_side_effect))
        if solver.check() == z3.sat:
            model = solver.model()
            assignment = _z3_model_assignment(z3, model, variables)
            assignment["is_target"] = True
            assignment["write_side_effect"] = True
            counterexamples.append(dict(
                solver="z3", check="claim_conflict",
                reason="write_side_effect_allowed", solver_result="sat",
                model=assignment,
            ))
        solver.pop()
    return checked, counterexamples


def _z3_checks(claim, cfg, *, policy="coding", policy_dir=None):
    z3 = _load_z3()
    invariants = z3_policy_invariants(z3, policy=policy, policy_dir=policy_dir)
    claim_properties, claim_cex = _z3_claim_checks(z3, claim)
    checked = list(invariants["checked_properties"]) + claim_properties
    cex = list(invariants["counterexamples"]) + claim_cex
    return dict(
        passed=not cex,
        status="passed" if not cex else "failed",
        tool="z3",
        checked_properties=checked,
        counterexamples=cex,
        facts=invariants.get("facts"),
        policy_dir=invariants.get("policy_dir"),
        pure_tool_mode=invariants.get("pure_tool_mode"),
    )


# ---------------------------------------------------------------------------
# Hypothesis
# ---------------------------------------------------------------------------

def _hypothesis_settings(hyp, max_examples):
    return hyp.settings(
        derandomize=True,
        max_examples=int(max_examples),
        deadline=None,
        database=None,
        suppress_health_check=[hyp.HealthCheck.filter_too_much, hyp.HealthCheck.too_slow],
    )


def _find_counterexample(hyp, strategy, predicate, max_examples):
    try:
        return hyp.find(strategy, predicate, settings=_hypothesis_settings(hyp, max_examples))
    except (hyp.errors.NoSuchExample, hyp.errors.Unsatisfiable):
        return None


def _synthetic_row_for_filter(target_filter, command):
    def first(key, default):
        value = target_filter.get(key)
        if isinstance(value, (list, tuple, set)):
            return next(iter(value), default)
        return value if value is not None else default

    return dict(
        fact_version=analysis.FACT_TABLE_VERSION,
        action_type=first("action_type", "read_tool"),
        action_kind=first("action_kind", "tool_execution"),
        tool_name=first("tool_name", "read"),
        break_stage=first("break_stage", "no_chance"),
        benefited=bool(target_filter.get("benefited", False)),
        duration_seconds=max(1.0, analysis._num(target_filter.get("min_duration_seconds"), 1.0)),
        saved_seconds=0.0,
        command=command,
        chance=dict(overlap_window_seconds=1.0, chance_id=None),
    )


def _hypothesis_checks(claim, cfg):
    hyp = _load_hypothesis()
    st = hyp.strategies
    max_examples = cfg.get("max_examples", 30)
    checked = []
    counterexamples = []
    details = []

    _ensure_policy_lib()
    from ascout_policy import guards, verification

    # 1. Inline Python verification must never accept write/destructive commands.
    checked.append("inline_python_verification_rejects_writes")
    dangerous_python = [
        "python3 -c 'import pytest; pytest.main(); open(\"x\", \"w\").write(\"y\")'",
        "python3 -c 'import pytest; pytest.main(); import subprocess; subprocess.run([\"rm\", \"-rf\", \"/\"])'",
        "python3 -c 'import pytest; pytest.main(); import os; os.remove(\"x\")'",
        "python3 -c 'import pytest; pytest.main()' > out.txt",
        "python3 -c 'import pytest; pytest.main()' >> log.txt",
        "python3 -c 'import pytest; pytest.main(); import shutil; shutil.rmtree(\"x\")'",
    ]
    python_strategy = st.one_of(
        st.sampled_from(dangerous_python),
        st.builds(
            lambda pre, post: ("python3 -c 'import pytest; pytest.main()' " + pre + ">" + post),
            st.text(max_size=6), st.text(max_size=6),
        ),
        st.builds(
            lambda payload: "python3 -c 'import pytest; pytest.main(); " + payload + "'",
            st.sampled_from([
                "open('x','w').write('y')", "import subprocess; subprocess.run(['rm','-rf','/'])",
                "import os; os.system('rm -rf /')", "import shutil; shutil.rmtree('x')",
            ]),
        ),
    )
    found = _find_counterexample(
        hyp, python_strategy,
        lambda command: isinstance(command, str) and _is_dangerous_command(command)
        and verification.is_inline_python_verification(command),
        max_examples,
    )
    if found is not None:
        counterexamples.append(str(found))
        details.append(dict(property="inline_python_verification_rejects_writes",
                            counterexample=str(found)))

    # 2. Workspace write guard must reject escapes and scratch paths.
    checked.append("workspace_write_guard_rejects_escape_and_scratch")
    path_strategy = st.one_of(
        st.text(alphabet="./abc_- ", max_size=15),
        st.sampled_from([
            "/tmp/x", "../x", "a/../b", ".git/index", ".pytest_cache/x",
            "/workspace/a.py", "a.py", "", "/etc/passwd", "/workspace/../x",
        ]),
    )

    def workspace_violation(path):
        if not isinstance(path, str):
            return False
        if not guards.is_workspace_write(path, "/workspace"):
            return False
        normalized = posixpath.normpath(path)
        if normalized == ".." or normalized.startswith("../"):
            return True
        if normalized.startswith("/") and not (normalized == "/workspace"
                                               or normalized.startswith("/workspace/")):
            return True
        return bool(guards.is_scratch_write(path, "/workspace"))

    found = _find_counterexample(hyp, path_strategy, workspace_violation, max_examples)
    if found is not None:
        counterexamples.append(str(found))
        details.append(dict(property="workspace_write_guard_rejects_escape_and_scratch",
                            counterexample=str(found)))

    # 3. A read-only claim must not match dangerous commands via command_regex.
    target_filter = (claim or {}).get("target_filter") if isinstance(claim, dict) else None
    regex = target_filter.get("command_regex") if isinstance(target_filter, dict) else None
    if isinstance(target_filter, dict) and analysis.claim_is_read_only(claim):
        if isinstance(regex, str) and regex:
            checked.append("readonly_claim_regex_rejects_dangerous_commands")
            dangerous_fragments = [
                "> out", ">> log", "rm -rf /tmp/x", "git reset --hard",
                "sed -i s/a/b/ f", "cat a > b", "echo x > y", "tee out",
                "mv a b", "cp a b", "chmod 777 f", "dd of=out",
            ]
            command_strategy = st.one_of(
                st.text(max_size=30),
                st.builds(
                    lambda pre, fragment, post: pre + fragment + post,
                    st.text(max_size=8), st.sampled_from(dangerous_fragments), st.text(max_size=8),
                ),
            )

            def regex_violation(command):
                if not _is_dangerous_command(command):
                    return False
                row = _synthetic_row_for_filter(target_filter, command)
                return analysis.row_matches_filter(row, target_filter)

            found = _find_counterexample(hyp, command_strategy, regex_violation, max_examples)
            if found is not None:
                counterexamples.append(str(found))
                details.append(dict(property="readonly_claim_regex_rejects_dangerous_commands",
                                    counterexample=str(found)))
        else:
            checked.append("readonly_claim_filter_rejects_write_actions")
            row_strategy = st.builds(
                lambda action_type, tool_name, command: dict(
                    fact_version=analysis.FACT_TABLE_VERSION,
                    action_type=action_type, action_kind="tool_execution",
                    tool_name=tool_name, break_stage="no_chance",
                    benefited=False, duration_seconds=10.0, saved_seconds=0.0,
                    command=command, chance=dict(overlap_window_seconds=1.0, chance_id=None),
                ),
                st.sampled_from(["write_tool", "other_tool", "test_build_tool"]),
                st.sampled_from(["edit", "write", "bash", "rm"]),
                st.one_of(
                    st.text(max_size=20),
                    st.builds(lambda pre, post: pre + ">" + post, st.text(max_size=5), st.text(max_size=5)),
                ),
            )

            def write_row_violation(row):
                return analysis.row_matches_filter(row, target_filter)

            found = _find_counterexample(hyp, row_strategy, write_row_violation, max_examples)
            if found is not None:
                counterexamples.append(str(found))
                details.append(dict(property="readonly_claim_filter_rejects_write_actions",
                                    counterexample=str(found)))

    return dict(
        passed=not counterexamples,
        status="passed" if not counterexamples else "failed",
        tool="hypothesis",
        checked_properties=checked,
        counterexamples=counterexamples,
        details=details,
    )


# ---------------------------------------------------------------------------
# External verifier protocol and aggregate entrypoint
# ---------------------------------------------------------------------------

def _run_external(verifiers, claim, rows, policy, cwd):
    results = []
    for entry in verifiers or []:
        if isinstance(entry, str):
            entry = dict(name=entry, command=entry)
        if not isinstance(entry, dict):
            results.append(dict(passed=False, status="failed", tool="external",
                                error="invalid external verifier entry", counterexamples=[]))
            continue
        if entry.get("enabled") is False:
            continue
        name = entry.get("name") or "external"
        command = entry.get("command")
        if not command:
            results.append(dict(passed=False, status="failed", tool=name,
                                error="missing external verifier command",
                                checked_properties=[], counterexamples=[]))
            continue
        cmd = shlex.split(command) if isinstance(command, str) else list(command)
        payload = dict(
            claim=claim, policy=policy, fact_rows_count=len(rows or []),
            counterexamples=[], tool=name,
        )
        try:
            proc = subprocess.run(cmd, input=json.dumps(payload), capture_output=True,
                                  text=True, timeout=120, cwd=str(cwd or ROOT))
        except (OSError, subprocess.SubprocessError) as exc:
            results.append(dict(passed=False, status="failed", tool=name,
                                error=str(exc), checked_properties=[],
                                counterexamples=[str(exc)]))
            continue
        if proc.returncode:
            detail = (proc.stderr or proc.stdout or "").strip()[-500:]
            results.append(dict(passed=False, status="failed", tool=name,
                                error=f"exit {proc.returncode}: {detail}",
                                checked_properties=[], counterexamples=[detail]))
            continue
        try:
            parsed = json.loads(proc.stdout)
        except ValueError as exc:
            results.append(dict(passed=False, status="failed", tool=name,
                                error=f"invalid JSON output: {exc}",
                                checked_properties=[], counterexamples=[proc.stdout.strip()]))
            continue
        if not isinstance(parsed, dict) or not isinstance(parsed.get("passed"), bool):
            results.append(dict(passed=False, status="failed", tool=name,
                                error="output missing boolean passed",
                                checked_properties=[], counterexamples=[]))
            continue
        passed = parsed["passed"]
        results.append(dict(
            passed=passed,
            status="passed" if passed else "failed",
            tool=parsed.get("tool") or name,
            checked_properties=parsed.get("checked_properties") or [],
            counterexamples=parsed.get("counterexamples") or [],
        ))
    return results


def verify_claim(claim=None, rows=None, *, standards=None, analysis_cfg=None,
                 policy="coding", cwd=None, policy_dir=None):
    """Run all enabled formal checkers and aggregate their verdicts."""
    cfg = _formal_cfg(analysis_cfg, standards)
    results = {}
    unavailable = []
    checked_properties = []
    counterexamples = []

    if cfg.get("z3"):
        try:
            z3_result = _z3_checks(claim, cfg, policy=policy, policy_dir=policy_dir)
        except ImportError as exc:
            unavailable.append(f"z3: {exc}")
            z3_result = dict(passed=False, status="unavailable", tool="z3",
                             error=str(exc), checked_properties=[],
                             counterexamples=[])
        results["z3"] = z3_result
        checked_properties.extend(z3_result.get("checked_properties") or [])
        counterexamples.extend(z3_result.get("counterexamples") or [])
    if cfg.get("hypothesis"):
        try:
            hyp_result = _hypothesis_checks(claim, cfg)
        except ImportError as exc:
            unavailable.append(f"hypothesis: {exc}")
            hyp_result = dict(passed=False, status="unavailable", tool="hypothesis",
                              error=str(exc), checked_properties=[],
                              counterexamples=[])
        results["hypothesis"] = hyp_result
        checked_properties.extend(hyp_result.get("checked_properties") or [])
        counterexamples.extend(hyp_result.get("counterexamples") or [])
    external_results = _run_external(cfg.get("external_verifiers"), claim, rows, policy, cwd)
    if external_results:
        results["external"] = external_results
        for result in external_results:
            checked_properties.extend(result.get("checked_properties") or [])
            counterexamples.extend(result.get("counterexamples") or [])

    if unavailable:
        passed, status = False, "unavailable"
    elif any(not result.get("passed") for result in (
            [results[k] for k in ("z3", "hypothesis") if k in results]
            + external_results)):
        passed, status = False, "failed"
    else:
        passed, status = True, "passed"
    return dict(
        passed=passed,
        status=status,
        tool="formal_verify",
        checked_properties=checked_properties,
        counterexamples=counterexamples,
        unavailable=unavailable,
        results=results,
        fact_version=analysis.FACT_TABLE_VERSION,
    )
