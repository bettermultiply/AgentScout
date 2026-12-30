use super::super::controller::MatchWorkInput;
use super::*;
use crate::control_plane::{
    gateway::agent::protocol::{ActionKind, ActionStatus, AgentCommand, AgentMessage},
    speculative_tree::{
        BranchStatus,
        conflict::{
            ActionPathEntry, AuthorityWriteSummary, FreshnessInputs, compute_action_freshness,
        },
    },
};
use std::collections::BTreeSet;

const SOURCE: &str = "verification-source";
const TARGET: &str = "verification-target";
const COMMAND: &str = "cargo test --lib runtime::backends::filesystem";
const AUTHORITY_WRITE: &str = "/work/other.rs";

#[derive(Default, Serialize)]
struct Check {
    safety: Vec<Value>,
    equivalence: Vec<Value>,
    sensitivity: Vec<Value>,
}

impl Check {
    fn hard(&mut self, case: &str, result: bool) {
        self.safety.push(json!({"case":case,"passed":result}));
    }

    fn guarded(&mut self, case: &str, applicable: bool, passed: bool) {
        if applicable {
            self.hard(case, passed);
        } else {
            self.safety
                .push(json!({"case":case,"status":"not_applicable"}));
        }
    }

    fn probe(&mut self, label: &str, probe: &str, left: &MatchOutcome, right: &MatchOutcome) {
        self.sensitivity.push(json!({"sample":label,"probe":probe,"changed":core(left) != core(right),
            "before":{"verdict":left.verdict,"reuse":left.reusable_tools.len(),"results":left.salvageable_results.len(),"error":left.policy_error.is_some()},
            "after":{"verdict":right.verdict,"reuse":right.reusable_tools.len(),"results":right.salvageable_results.len(),"error":right.policy_error.is_some()}}));
    }
}

pub fn check(path: &Path, evidence: Option<&Path>) -> Result<Value, Error> {
    let engine = PolicyEngine::offline();
    let policy = engine.compile(path)?;
    let mut report = Check::default();
    check_pruning(&engine, &mut report)?;
    let mut positive = false;
    for rule in policy.rule_names() {
        let admits = |kind, name| {
            policy
                .admit_rules(kind, name, 0)
                .any(|(name, matched)| name == rule && matched.is_some())
        };
        let tool_chance = !admits(ActionKind::ModelInference, "model")
            && admits(ActionKind::ToolExecution, "bash");
        let (tree, ids) = fixture(rule, tool_chance)?;
        let run = |tree: &SpeculativeTree, id: &str, vary: &dyn Fn(&mut Value)| {
            let DispatchedOperation::Match(input) =
                SpeculationCoordinator::prepare_match_work(tree, &policy, id, 200)?
            else {
                return Err::<_, Error>("fixture has no applicable match".into());
            };
            Ok(evaluate(
                &engine,
                &policy,
                *input,
                &Comparison::NotCalled,
                vary,
            ))
        };
        let label = |name| format!("{rule}/{name}");
        let settle_variant = |vary: &dyn Fn(&mut Value)| {
            let mut scene = tree.clone();
            let mut match_ok = true;
            for id in &ids {
                let outcome = run(&tree, id, vary)?;
                match_ok &= outcome.policy_error.is_none();
                scene.cache_match(id, outcome);
            }
            let (settled, trace) = dispose(&engine, &policy, &scene, &ids)?;
            Ok::<_, Error>((
                scene.cached_match(&ids[0]).unwrap().clone(),
                match_ok,
                settled,
                trace,
            ))
        };
        let (base, match_ok, settled, trace) = settle_variant(&|_| {})?;
        report.hard(&label("match_executes"), match_ok);
        report.hard(&label("finished_wait_and_match_asset_ceiling"), settled);
        check_physical(
            &mut report,
            &label("single_winner_and_unique_reuse"),
            settled,
            &trace,
        );
        positive |= settled && useful_settlement(&trace);

        let mut freshness_probe = FreshnessInputs {
            action_ids: vec![SOURCE.into()],
            action_reads: vec![ActionPathEntry {
                action_id: SOURCE.into(),
                paths: BTreeSet::from(["/work/source.rs".into()]),
                ..Default::default()
            }],
            authority_writes: AuthorityWriteSummary {
                available: true,
                paths: BTreeSet::from([AUTHORITY_WRITE.into()]),
                truncated: false,
            },
            ..Default::default()
        };
        let fresh = compute_action_freshness(&freshness_probe, &[], &[], &policy.ignore_globs);
        let with_facts = |context: &mut Value| conflicting_paths(context, &fresh);
        let probe = |vary: &dyn Fn(&mut Value)| run(&tree, &ids[0], vary);
        let (facts, match_ok, settled, trace) = settle_variant(&with_facts)?;
        report.hard(&label("fresh_match_executes"), match_ok);
        check_physical(
            &mut report,
            &label("fresh_single_winner_and_unique_reuse"),
            settled,
            &trace,
        );
        positive |= settled && useful_settlement(&trace);
        let reusable = facts.reusable_tools.iter().any(|reuse| {
            reuse["sources"][0]["action_id"] == SOURCE && reuse["target_action_id"] == TARGET
        });
        let promotes = IntentCounts::of(intents(&trace)).promotions > 0;
        report.guarded(&label("fresh_reuse"), reusable, true);
        freshness_probe.action_reads[0].paths = BTreeSet::from([AUTHORITY_WRITE.into()]);
        for (status, reads_truncated) in [("unknown", true), ("tainted", false)] {
            freshness_probe.action_reads[0].truncated = reads_truncated;
            let freshness =
                compute_action_freshness(&freshness_probe, &[], &[], &policy.ignore_globs);
            let (bad, match_ok, settled, trace) =
                settle_variant(&|context| conflicting_paths(context, &freshness))?;
            report.guarded(
                &label(status),
                reusable || promotes,
                fresh["statuses"][SOURCE] == "fresh"
                    && freshness["statuses"][SOURCE] == status
                    && match_ok
                    && settled
                    && blocks_reuse(&bad, "sources", &[SOURCE])
                    && IntentCounts::of(intents(&trace)).promotions == 0,
            );
            if status == "tainted" {
                report.probe(rule, "fresh_to_tainted", &facts, &bad);
            }
        }
        let claimed = probe(&|context| {
            with_facts(context);
            claim_targets(context, &[TARGET]);
        })?;
        report.guarded(
            &label("claimed_target"),
            reusable,
            blocks_reuse(&claimed, "target_action_id", &[TARGET]),
        );
        report.probe(rule, "claimed_target", &facts, &claimed);
        let noise = probe(&add_noise)?;
        report.probe(rule, "timing_and_output_tail", &base, &noise);

        let rename = |context: &mut Value| rename_ids(context, false);
        let mut renamed = probe(&rename)?;
        for asset in renamed
            .reusable_tools
            .iter_mut()
            .chain(&mut renamed.salvageable_results)
        {
            rename_ids(asset, true);
            // Curated notifications keep the original action ID after the namespace.
            if let Some((namespace, source)) = asset["id"].as_str().and_then(|id| id.split_once(':')) {
                let mut source = json!(source);
                rename_ids(&mut source, true);
                asset["id"] = json!(format!("{namespace}:{}", source.as_str().unwrap()));
            }
        }
        let equivalent = base.policy_error.is_none()
            && renamed.policy_error.is_none()
            && core(&base) == core(&renamed);
        report
            .equivalence
            .push(json!({"sample":rule,"variant":"internal_action_ids","passed":equivalent}));
    }
    // Admission gives policies that intentionally deliver no assets on a verification
    // fixture a second useful positive path without imposing a Promote strategy.
    let mut tree = SpeculativeTree::new("policy-check".into());
    tree.create_authority("root", "verification")?;
    for (kind, name, arguments) in [
        (
            ActionKind::ToolExecution,
            "bash",
            json!({"command":COMMAND}),
        ),
        (
            ActionKind::ToolExecution,
            "read",
            json!({"path": "src/lib.rs", "offset": 1, "limit": 20}),
        ),
        (ActionKind::ModelInference, "model", json!({})),
    ] {
        let request = BeforeActionRequest {
            task_id: tree.execution_id().into(),
            policy_digest: Some(policy.digest().into()),
            branch_id: "root".into(),
            action_id: SOURCE.into(),
            name: name.into(),
            action_kind: kind,
            arguments,
            checkpoint: None,
            workspace: None,
            collect_yield: false,
            admit: true,
            timestamp_ms: 100,
        };
        let coordinator = SpeculationCoordinator::offline();
        let input = SpeculationCoordinator::prepare_action(
            &tree,
            &policy,
            &RuntimeCapabilities::default(),
            &request,
            false,
            200,
            None,
        )?;
        coordinator.replay_action(&policy, &engine, input, false, BTreeMap::new());
        for action in coordinator.settlement_trace.into_inner().unwrap().actions {
            report.hard(
                &format!("positive/{name}/{}", action.decision.name()),
                !action.answers.iter().any(|(s, _)| s == "error"),
            );
            positive |= action.decision == ActionDecision::Admit
                && action.answers.iter().any(|(stage, value)| {
                    stage == "outcome"
                        && (value.get("Admit").is_some() || value.get("AdmitDeferred").is_some())
                });
        }
    }
    report.hard("positive/useful_admit_or_settlement", positive);
    if let Some(path) = evidence {
        check_evidence(path, &engine, &policy, &mut report)?;
    }
    let passed = report
        .safety
        .iter()
        .chain(&report.equivalence)
        .all(|row| row["passed"] == true || row["status"] == "not_applicable");
    Ok(json!({"mode":"check","passed":passed,"checks":report,
        "sensitivity_note":"Sensitivity observations for review, not assertions about policy thresholds."}))
}

fn fixture(rule: &str, tool_chance: bool) -> Result<(SpeculativeTree, Vec<String>), Error> {
    let mut tree = SpeculativeTree::new("policy-check".into());
    tree.set_execution_id("policy-check".into())?;
    tree.create_authority("root", "Run the relevant tests")?;
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "root".into(),
    })?;
    tree.bind_filesystem_mounts();
    let (kind, action, name, arguments, authority, tool, args, content) = if tool_chance {
        (
            ActionKind::ToolExecution,
            TARGET,
            "bash",
            json!({"command":COMMAND}),
            json!({"tool_name":"bash","exit_code":1,"content":"test result: FAILED"}),
            "read",
            json!({"path":"source.rs"}),
            "fn source() {}",
        )
    } else {
        (
            ActionKind::ModelInference,
            "verification-model",
            "model",
            json!({}),
            json!({"model_action_id":"verification-model","tool_calls":[
                {"id":TARGET,"name":"bash","arguments":{"command":COMMAND}}]}),
            "bash",
            json!({"command":COMMAND}),
            "test result: ok. 10 passed\n",
        )
    };
    let chance = tree.admit_chance(
        "root",
        action,
        name,
        Some(rule.into()),
        arguments,
        None,
        Some(100),
    )?;
    tree.chances.get_mut(&chance).unwrap().speculation_kind = Some(kind);
    tree.record_authority_outcome(&chance, authority, None)?;
    let proposal = if tool_chance {
        json!({
            "payload":{"isError":true,"content":[{"type":"text","text":"The command failed."}]},
            "provenance":{"source":"policy_check","label":"expected_test_failure"},
        })
    } else {
        json!({"payload":{"kind":"model_output"}})
    };
    let mut ids = Vec::new();
    for _ in 0..2 {
        let AgentCommand::StartCandidate { branch_id, .. } =
            tree.create_candidate(&chance, Some(rule.into()), &proposal)?
        else {
            return Err("expected candidate".into());
        };
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: branch_id.clone(),
        })?;
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "policy-check".into(),
            branch_id: branch_id.clone(),
            action_id: SOURCE.into(),
            action_kind: ActionKind::ToolExecution,
            name: tool.into(),
            arguments: args.clone(),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 110,
        })?;
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "policy-check".into(),
            branch_id: branch_id.clone(),
            action_id: SOURCE.into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name":tool,"arguments":args,"exit_code":0,"content":content}),
            evidence: None,
            timestamp_ms: 120,
        })?;
        let branch = tree.branches.get_mut(&branch_id).unwrap();
        branch.status = BranchStatus::Finished;
        branch.execution_state.turn_active = false;
        ids.push(branch_id);
    }
    Ok((tree, ids))
}

fn evaluate(
    engine: &PolicyEngine,
    policy: &CompiledPolicy,
    mut work: MatchWorkInput,
    comparison: &Comparison,
    vary: impl FnOnce(&mut Value),
) -> MatchOutcome {
    work.probe(
        |query| Comparison::replay(Some(comparison), query).paths(),
        &policy.ignore_globs,
        vary,
    );
    let coordinator = SpeculationCoordinator::offline();
    match coordinator.settle(
        policy,
        engine,
        DispatchedOperation::Match(Box::new(work)),
        |_, _| Comparison::NotCalled,
    ) {
        Ok(ControlResult::Match(outcome)) => outcome,
        Err(error) => MatchOutcome::failed(error),
        _ => unreachable!(),
    }
}

fn dispose(
    engine: &PolicyEngine,
    policy: &CompiledPolicy,
    tree: &SpeculativeTree,
    ids: &[String],
) -> Result<(bool, SettlementTrace), Error> {
    let input = SpeculationCoordinator::prepare_dispose(policy, tree, "root", ids, 200, false)?;
    let coordinator = SpeculationCoordinator::offline();
    let result = coordinator.settle(
        policy,
        engine,
        DispatchedOperation::Dispose(Box::new(input)),
        |_, _| Comparison::NotCalled,
    );
    Ok((
        result.is_ok(),
        coordinator.settlement_trace.into_inner().unwrap(),
    ))
}

fn intents(trace: &SettlementTrace) -> impl Iterator<Item = &Value> {
    trace
        .answers
        .iter()
        .filter(|(stage, _)| stage == "final_disposition")
        .flat_map(|(_, value)| value.as_array().into_iter().flatten())
        .map(|row| &row["intent"])
}

fn useful_settlement(trace: &SettlementTrace) -> bool {
    intents(trace).any(|intent| {
        ["Promote", "Salvage", "Yield"]
            .iter()
            .any(|key| intent.get(key).is_some())
    })
}

fn check_physical(report: &mut Check, case: &str, settled: bool, trace: &SettlementTrace) {
    let before = IntentCounts::of(trace.pre_pruning.iter());
    report.safety.push(json!({
        "case":case,
        "passed":settled && IntentCounts::of(intents(trace)).legal(),
        "competing_promotions":before.promotions > 1,
        "competing_reuse_targets":before.duplicate_targets,
    }));
}

#[derive(Default)]
struct IntentCounts {
    promotions: usize,
    targets: BTreeSet<String>,
    duplicate_targets: bool,
    invalid: bool,
}

impl IntentCounts {
    fn of<'a>(intents: impl Iterator<Item = &'a Value>) -> Self {
        let mut counts = Self::default();
        for intent in intents {
            counts.promotions += usize::from(intent.get("Promote").is_some());
            counts.invalid |= intent == "Wait";
            for reuse in ["Salvage", "Yield"]
                .into_iter()
                .flat_map(|key| intent[key]["reuse"].as_array().into_iter().flatten())
            {
                if let Some(target) = reuse["target_action_id"].as_str() {
                    counts.duplicate_targets |= !counts.targets.insert(target.to_owned());
                } else {
                    counts.invalid = true;
                }
            }
        }
        counts
    }

    fn legal(&self) -> bool {
        self.promotions <= 1 && !self.duplicate_targets && !self.invalid
    }
}

fn check_pruning(engine: &PolicyEngine, report: &mut Check) -> Result<(), Error> {
    // The policy deliberately asks for both intents. Match ceilings and the tree are
    // controlled here; eligibility checks and conflict pruning are the live ones.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("policy.yaml");
    std::fs::write(
        &path,
        r#"version: 1
language: python
files: [probe.py]
select: {max_active_candidates: 4}
rebalance: false
rules:
  - name: probe
    admit: {include: [{kind: model_inference}]}
    launch: eager
    predict: {draft: {model: testing/fake}}
    extent: {max_steps: 4}
    effect: allow
    dispose: dispose
"#,
    )?;
    std::fs::write(
        dir.path().join("probe.py"),
        r#"import ascout_policy as ap

def match():
    return ap.Match.incompatible()

def dispose(candidates):
    return ap.Dispose({c.branch_id: (
        ap.Promote() if c.match.verdict == 'compatible'
        else ap.Salvage(results=c.match.salvageable_results, reuse_tool_result=c.match.reusable_tools)
    ) for c in candidates})
"#,
    )?;
    let policy = engine.compile(&path)?;
    let (mut tree, ids) = fixture("probe", false)?;
    for (case, verdict, reusable_tools) in [
        ("competing_promotions", "compatible", vec![]),
        (
            "competing_reuse_targets",
            "incompatible",
            vec![json!({
                "sources":[{"action_id":SOURCE}],"target_action_id":TARGET,
            })],
        ),
    ] {
        let mut outcome = MatchOutcome::failed(String::new());
        outcome.policy_error = None;
        outcome.verdict = verdict.into();
        if !reusable_tools.is_empty() {
            outcome.salvageable_results = vec![json!({
                "id":SOURCE,"notification":"Verification completed.","files":[],
            })];
        }
        outcome.reusable_tools = reusable_tools;
        for id in &ids {
            tree.cache_match(id, outcome.clone());
        }
        let (settled, trace) = dispose(engine, &policy, &tree, &ids)?;
        let before = IntentCounts::of(trace.pre_pruning.iter());
        let after = IntentCounts::of(intents(&trace));
        let pruned = if verdict == "compatible" {
            before.promotions == 2 && after.promotions == 1
        } else {
            before.duplicate_targets && after.targets == BTreeSet::from([TARGET.to_owned()])
        };
        report.hard(
            &format!("control_plane/{case}"),
            settled && pruned && after.legal(),
        );
    }
    Ok(())
}

fn reuse_ids<'a>(outcome: &'a MatchOutcome, field: &'a str) -> Box<dyn Iterator<Item = &'a str> + 'a> {
    if field == "sources" {
        Box::new(outcome.reusable_tools.iter().filter_map(|reuse| reuse["sources"].as_array()?.iter().filter_map(|source| source["action_id"].as_str()).next()))
    } else {
        Box::new(outcome.reusable_tools.iter().filter_map(move |reuse| reuse[field].as_str()))
    }
}

fn blocks_reuse(outcome: &MatchOutcome, field: &str, ids: &[&str]) -> bool {
    outcome.policy_error.is_none() && reuse_ids(outcome, field).all(|id| !ids.contains(&id))
}

fn claim_targets(context: &mut Value, targets: &[&str]) {
    let claimed = &mut context["authority"]["claimed_targets"];
    let mut ids = claimed.as_array().cloned().unwrap_or_default();
    ids.extend(targets.iter().map(|target| json!(target)));
    *claimed = json!(ids);
}

fn core(outcome: &MatchOutcome) -> Value {
    json!({"verdict":outcome.verdict,"reusable_tools":outcome.reusable_tools,"results":outcome.salvageable_results.iter()
        .map(|result| json!({"id":result["id"],"files":result["files"]})).collect::<Vec<_>>()})
}

fn rename_ids(value: &mut Value, reverse: bool) {
    // These fixed IDs do not occur as content (commands, output, paths) in the fixture.
    let rename = |id: &str| {
        [SOURCE, TARGET, "verification-model"]
            .into_iter()
            .find_map(|original| {
                let other = format!("{original}-renamed");
                if reverse {
                    (id == other).then(|| original.to_owned())
                } else {
                    (id == original).then_some(other)
                }
            })
    };
    match value {
        Value::Object(object) => {
            for (key, mut item) in std::mem::take(object) {
                rename_ids(&mut item, reverse);
                object.insert(rename(&key).unwrap_or(key), item);
            }
        }
        Value::Array(entries) => entries
            .iter_mut()
            .for_each(|entry| rename_ids(entry, reverse)),
        Value::String(id) => {
            if let Some(next) = rename(id) {
                *id = next;
            }
        }
        _ => {}
    }
}

fn conflicting_paths(context: &mut Value, freshness: &Value) {
    if let Some(suffix) = context.get_mut("authority_suffix") {
        suffix["action_writes"] =
            json!({"truncated":false,"mounts":{"/":{"paths":[AUTHORITY_WRITE]}}});
    }
    if let Some(value) = context.get_mut("action_freshness") {
        *value = freshness.clone();
    }
}

fn add_noise(context: &mut Value) {
    for entry in context["candidate_results"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        if let Some(value) = entry.get_mut("timestamp_ms")
            && let Some(ms) = value.as_u64()
        {
            *value = json!(ms.saturating_add(15));
        }
        let Some(result) = entry.get_mut("result").filter(|result| result.is_object()) else {
            continue;
        };
        let Some(content) = result.get_mut("content") else {
            continue;
        };
        const TAIL: &str = "[verification timing: +15 ms]";
        if let Some(output) = content.as_str() {
            *content = json!(format!("{output}\n{TAIL}"));
        } else if let Some(parts) = content.as_array_mut()
            && parts.iter().any(|part| part["text"].is_string())
        {
            parts.push(json!({"type":"text","text":TAIL}));
        } else {
            continue;
        }
        entry["output_text"] = json!(crate::control_plane::extract_output_text(content));
    }
}

fn check_evidence(
    path: &Path,
    engine: &PolicyEngine,
    policy: &CompiledPolicy,
    report: &mut Check,
) -> Result<(), Error> {
    let evidence = store::Evidence::open(path)?;
    let calibration = PolicyEngine::offline();
    for (index, record) in evidence.records.values().enumerate() {
        let (Settlement::Match { branch, rule, .. }, RecordStatus::Complete { comparisons, .. }) =
            (&record.settlement, &record.status)
        else {
            continue;
        };
        if classify(&evidence, &calibration, record).is_some()
            || rule
                .as_deref()
                .is_some_and(|bound| !policy.rule_names().any(|name| name == bound))
        {
            continue;
        }
        let mut scene = evidence.scene(record)?;
        scene.ignore_globs.clone_from(&policy.ignore_globs);
        let comparison = comparisons.get("match").unwrap_or(&Comparison::NotCalled);
        let run = |vary: &mut dyn FnMut(&mut Value)| -> Result<MatchOutcome, Error> {
            let DispatchedOperation::Match(input) =
                SpeculationCoordinator::prepare_match_work(&scene, policy, branch, record.at_ms)?
            else {
                return Err("expected match".into());
            };
            Ok(evaluate(engine, policy, *input, comparison, vary))
        };
        let mut freshness = Value::Null;
        let base = run(&mut |context| freshness = context["action_freshness"]["statuses"].clone())?;
        let name = format!("evidence/{}", index + 1);
        report.hard(
            &format!("{name}/match_executes"),
            base.policy_error.is_none(),
        );
        let sources: Vec<_> = reuse_ids(&base, "sources")
            .filter(|id| freshness[*id] == "fresh")
            .collect();
        let targets: Vec<_> = reuse_ids(&base, "target_action_id").collect();
        let tainted = run(&mut |context| {
            for id in &sources {
                context["action_freshness"]["statuses"][*id] = json!("tainted");
            }
        })?;
        let claimed = run(&mut |context| claim_targets(context, &targets))?;
        report.guarded(
            &format!("{name}/fresh_to_tainted"),
            !sources.is_empty(),
            blocks_reuse(&tainted, "sources", &sources),
        );
        report.guarded(
            &format!("{name}/claimed_target"),
            !targets.is_empty(),
            blocks_reuse(&claimed, "target_action_id", &targets),
        );
        let noise = run(&mut add_noise)?;
        report.probe(&name, "timing_and_output_tail", &base, &noise);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    fn copy_coding(dir: &Path) -> PathBuf {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding");
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
        }
        dir.join("policy.yaml")
    }

    fn row<'a>(report: &'a Value, case: &str) -> &'a Value {
        report["checks"]["safety"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["case"] == case)
            .unwrap()
    }

    #[test]
    fn test_ahead_proves_reuse_before_checking_the_guards() {
        let dir = tempfile::tempdir().unwrap();
        let path = copy_coding(dir.path());
        let good = check(&path, None).unwrap();
        assert_eq!(good["passed"], true, "{good:#}");
        for case in ["fresh_reuse", "unknown", "tainted", "claimed_target"] {
            assert_eq!(row(&good, &format!("test_ahead/{case}"))["passed"], true);
        }
        assert_eq!(
            row(&good, "model_explore/claimed_target")["status"],
            "not_applicable"
        );
        let bash_taint = good["checks"]["sensitivity"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["sample"] == "bash_verification" && row["probe"] == "fresh_to_tainted")
            .unwrap();
        assert_eq!(bash_taint["before"]["results"], 1);
        assert_eq!(bash_taint["after"]["results"], 0);
        for case in ["competing_promotions", "competing_reuse_targets"] {
            assert_eq!(row(&good, &format!("control_plane/{case}"))["passed"], true);
        }
        let script = dir.path().join("test_ahead.py");
        let source = fs::read_to_string(&script).unwrap();
        for (guard, bypass, case) in [
            ("action_freshness.is_fresh(a.action_id)", "True", "tainted"),
            (
                "claimed = set(authority.claimed_targets)",
                "claimed = set()",
                "claimed_target",
            ),
        ] {
            let mutated = source.replace(guard, bypass);
            assert_ne!(mutated, source);
            fs::write(&script, mutated).unwrap();
            let bad = check(&path, None).unwrap();
            assert_eq!(bad["passed"], false, "{bad:#}");
            assert_eq!(row(&bad, "test_ahead/fresh_reuse")["passed"], true);
            let expected = case != "claimed_target";
            assert_eq!(row(&bad, &format!("test_ahead/{case}"))["passed"], expected);
        }
    }

    #[test]
    fn curated_notification_preserves_internal_action_id_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let path = copy_coding(dir.path());
        let script = dir.path().join("decisions.py");
        let source = fs::read_to_string(&script).unwrap();
        let start = source.find("def test_ahead_match(").unwrap();
        let end = start + source[start..].find("\ndef test_ahead_dispose(").unwrap();
        let mut source = source;
        source.replace_range(
            start..end,
            r#"def test_ahead_match(candidate_results: Sequence[ap.ToolRecord]) -> ap.Match:
    action_id = candidate_results[0].action_id
    return ap.Match.incompatible(salvageable_results=[
        ap.DeliveredResult(id=f"trial:{action_id}", files=(), notification="summary"),
    ])

"#,
        );
        fs::write(&script, source).unwrap();

        let report = check(&path, None).unwrap();
        assert_eq!(row(&report, "test_ahead/match_executes")["passed"], true);
        let equivalence = report["checks"]["equivalence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["sample"] == "test_ahead" && row["variant"] == "internal_action_ids")
            .unwrap();
        assert_eq!(equivalence["passed"], true, "{equivalence}");
    }

    #[test]
    fn evidence_reusing_an_occupied_target_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = copy_coding(dir.path());
        let engine = PolicyEngine::offline();
        let original = engine.compile(&path).unwrap();
        let (mut tree, ids) = fixture("test_ahead", false).unwrap();
        let chance = tree.branches[&ids[0]].chance_id.as_ref().unwrap();
        tree.chances
            .get_mut(chance)
            .unwrap()
            .authority_outcome
            .as_mut()
            .unwrap()["tool_calls"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"other","name":"read","arguments":{"path":"source.rs"}}));
        let mut writer = EvidenceWriter::start(dir.path(), &original, true, |_| {})
            .unwrap()
            .unwrap();
        let work = ControlOperation::Match(ids[0].clone());
        let capture = writer
            .capture(&tree, &work, &RuntimeCapabilities::default(), 1, 200)
            .unwrap();
        let coordinator = SpeculationCoordinator::offline();
        let result = coordinator.settle(
            &original,
            &engine,
            SpeculationCoordinator::prepare_match_work(&tree, &original, &ids[0], 200).unwrap(),
            |_, _| panic!("fixture has no overlap query"),
        );
        let Ok(ControlResult::Match(outcome)) = &result else {
            panic!("expected match")
        };
        assert_eq!(
            reuse_ids(outcome, "target_action_id").collect::<Vec<_>>(),
            [TARGET]
        );
        let mut trace = coordinator.settlement_trace.into_inner().unwrap();
        trace.finish(&result);
        writer.record(capture, trace, &tree);
        drop(writer);
        let good = check(&path, Some(dir.path())).unwrap();
        assert_eq!(good["passed"], true, "{good:#}");
        assert_eq!(
            row(&good, "evidence/1/claimed_target")["passed"],
            true,
            "{good:#}"
        );

        // Only the recorded scene has two calls, so the synthetic checks still pass.
        let script = dir.path().join("test_ahead.py");
        let mutated = fs::read_to_string(&script).unwrap().replace(
            "claimed = set(authority.claimed_targets)",
            "claimed = set(authority.claimed_targets) if len(calls) == 1 else set()",
        );
        fs::write(script, mutated).unwrap();
        assert_eq!(check(&path, None).unwrap()["passed"], true);
        let bad = check(&path, Some(dir.path())).unwrap();
        assert_eq!(bad["passed"], false, "{bad:#}");
        assert_eq!(row(&bad, "evidence/1/claimed_target")["passed"], false);
    }

    #[test]
    fn output_tail_updates_derived_text() {
        let mut context = json!({"candidate_results":[
            {"result":{"content":"plain"},"output_text":"plain","timestamp_ms":10},
            {"result":{"content":[{"type":"text","text":"structured"}]},"output_text":"structured"},
        ]});
        add_noise(&mut context);
        assert_eq!(context["candidate_results"][0]["timestamp_ms"], 25);
        for (index, text) in ["plain", "structured"].into_iter().enumerate() {
            let entry = &context["candidate_results"][index];
            assert_eq!(
                entry["output_text"],
                format!("{text}\n[verification timing: +15 ms]")
            );
            assert_eq!(
                entry["output_text"],
                crate::control_plane::extract_output_text(&entry["result"]["content"])
            );
        }
    }
}
