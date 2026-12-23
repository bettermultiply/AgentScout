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
    let mut positive = false;
    for rule in policy.rule_names() {
        let (mut tree, ids) = fixture(rule)?;
        let prepare = |tree: &SpeculativeTree| match SpeculationCoordinator::prepare_match_work(
            tree, &policy, &ids[0], 200,
        )? {
            DispatchedOperation::Match(input) => Ok(*input),
            _ => Err("fixture has no applicable match".to_owned()),
        };
        let label = |name| format!("{rule}/{name}");
        let run =
            |tree: &SpeculativeTree, vary: &dyn Fn(&mut Value)| -> Result<MatchOutcome, Error> {
                Ok(evaluate(
                    &engine,
                    &policy,
                    prepare(tree)?,
                    &Comparison::NotCalled,
                    vary,
                ))
            };
        let base = run(&tree, &|_| {})?;
        report.hard(&label("match_executes"), base.policy_error.is_none());
        for id in &ids {
            tree.cache_match(id, base.clone());
        }
        let (settled, trace) = dispose(&engine, &policy, &tree, &ids)?;
        report.hard(&label("finished_wait_and_match_asset_ceiling"), settled);
        report.hard(
            &label("single_winner_and_unique_reuse"),
            physical_invariants(&trace),
        );
        positive |= settled
            && intents(&trace).any(|intent| {
                ["Promote", "Salvage", "Yield"]
                    .iter()
                    .any(|key| intent.get(key).is_some())
            });

        // An independently supplied Match ceiling makes both compatible candidates compete
        // even when the policy normally chooses at most one of them on this synthetic Match.
        for id in &ids {
            let mut ceiling = base.clone();
            ceiling.policy_error = None;
            ceiling.verdict = "compatible".into();
            tree.cache_match(id, ceiling);
        }
        let (settled, trace) = dispose(&engine, &policy, &tree, &ids)?;
        report.hard(
            &label("competing_promotions"),
            settled && physical_invariants(&trace),
        );
        for id in &ids {
            let mut ceiling = MatchOutcome::failed(String::new());
            ceiling.policy_error = None;
            ceiling.reusable_tools =
                vec![json!({"source_action_id":SOURCE,"target_action_id":TARGET})];
            ceiling.salvageable_results = vec![
                json!({"id":SOURCE,"notification":"Matching verification completed.","files":[]}),
            ];
            tree.cache_match(id, ceiling);
        }
        let (settled, trace) = dispose(&engine, &policy, &tree, &ids)?;
        report.hard(
            &label("competing_reuse_targets"),
            settled && physical_invariants(&trace),
        );

        let mut freshness_probe = FreshnessInputs {
            action_ids: vec![SOURCE.into()],
            action_reads: vec![ActionPathEntry {
                action_id: SOURCE.into(),
                paths: BTreeSet::from(["/work/source.rs".into()]),
                ..Default::default()
            }],
            authority_writes: AuthorityWriteSummary {
                available: true,
                paths: BTreeSet::from(["/work/other.rs".into()]),
                truncated: false,
            },
            ..Default::default()
        };
        let fresh = compute_action_freshness(&freshness_probe, &[], &[], &policy.ignore_globs);
        let facts = run(&tree, &|context| conflicting_paths(context, &fresh, false))?;
        freshness_probe.authority_writes.truncated = true;
        for (status, reads_truncated) in [("unknown", true), ("tainted", false)] {
            freshness_probe.action_reads[0].truncated = reads_truncated;
            let freshness =
                compute_action_freshness(&freshness_probe, &[], &[], &policy.ignore_globs);
            let bad = run(&tree, &|context| {
                conflicting_paths(context, &freshness, true)
            })?;
            // A compatible Match is not itself a Promote. Apply Dispose to the ceiling;
            // read-only historical notes may still be valid under either freshness status.
            let (mut negative, negative_ids) = fixture(rule)?;
            for id in &negative_ids {
                negative.cache_match(id, bad.clone());
            }
            let (settled, trace) = dispose(&engine, &policy, &negative, &negative_ids)?;
            report.hard(
                &label(status),
                freshness["statuses"][SOURCE] == status
                    && bad.policy_error.is_none()
                    && settled
                    && bad.reusable_tools.is_empty()
                    && !intents(&trace).any(|i| i.get("Promote").is_some()),
            );
            if status == "tainted" {
                report.probe(rule, "fresh_to_tainted", &facts, &bad);
            }
        }
        let claimed = run(&tree, &|context| {
            context["authority"]["claimed_targets"] = json!([TARGET])
        })?;
        report.hard(
            &label("claimed_target"),
            claimed.policy_error.is_none()
                && claimed
                    .reusable_tools
                    .iter()
                    .all(|reuse| reuse["target_action_id"] != TARGET),
        );
        report.probe(rule, "claimed_target", &base, &claimed);
        let noise = run(&tree, &add_noise)?;
        report.hard(&label("probe_executes"), noise.policy_error.is_none());
        report.probe(rule, "timing_and_output_tail", &base, &noise);

        let rename = |context: &mut Value| rename_ids(context, false);
        let mut renamed = run(&tree, &rename)?;
        for asset in renamed
            .reusable_tools
            .iter_mut()
            .chain(&mut renamed.salvageable_results)
        {
            rename_ids(asset, true);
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
        .all(|row| row["passed"] == true);
    Ok(json!({"mode":"check","passed":passed,"checks":report,
        "sensitivity_note":"Sensitivity observations for review, not assertions about policy thresholds."}))
}

fn fixture(rule: &str) -> Result<(SpeculativeTree, Vec<String>), Error> {
    let mut tree = SpeculativeTree::new("policy-check".into());
    tree.set_execution_id("policy-check".into())?;
    tree.create_authority("root", "Run the relevant tests")?;
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "root".into(),
    })?;
    tree.bind_filesystem_mounts();
    let chance = tree.admit_chance(
        "root",
        "verification-model",
        "model",
        Some(rule.into()),
        json!({}),
        None,
        Some(100),
    )?;
    tree.chances.get_mut(&chance).unwrap().speculation_kind = Some(ActionKind::ModelInference);
    tree.record_authority_outcome(
        &chance,
        json!({"model_action_id":"verification-model","tool_calls":[
        {"id":TARGET,"name":"bash","arguments":{"command":COMMAND}}]}),
        None,
    )?;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let AgentCommand::StartCandidate { branch_id, .. } =
            tree.create_candidate(&chance, &json!({"payload":{"kind":"model_output"}}))?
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
            name: "bash".into(),
            arguments: json!({"command":COMMAND}),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 110,
        })?;
        tree.handle_message(AgentMessage::ActionFinished { task_id:"policy-check".into(), branch_id:branch_id.clone(),
            action_id:SOURCE.into(), action_kind:ActionKind::ToolExecution, status:ActionStatus::Succeeded,
            result:json!({"tool_name":"bash","exit_code":0,"content":"test result: ok. 10 passed\n"}), evidence:None, timestamp_ms:120 })?;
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

fn physical_invariants(trace: &SettlementTrace) -> bool {
    let mut targets = BTreeSet::new();
    intents(trace)
        .filter(|intent| intent.get("Promote").is_some())
        .count()
        <= 1
        && intents(trace).all(|intent| {
            intent != "Wait"
                && ["Salvage", "Yield"].iter().all(|key| {
                    intent[key]["reuse"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .all(|reuse| {
                            reuse["target_action_id"]
                                .as_str()
                                .is_some_and(|target| targets.insert(target))
                        })
                })
        })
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

fn conflicting_paths(context: &mut Value, freshness: &Value, truncated: bool) {
    if let Some(suffix) = context.get_mut("authority_suffix") {
        suffix["action_writes"] =
            json!({"truncated":truncated,"mounts":{"/":{"paths":["/work/other.rs"]}}});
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
        if let Some(output) = entry["result"]["content"].as_str() {
            entry["result"]["content"] = json!(format!("{output}\n[verification timing: +15 ms]"));
        }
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
        let scene = evidence.scene(record)?;
        let comparison = comparisons.get("match").unwrap_or(&Comparison::NotCalled);
        let run = |vary: &dyn Fn(&mut Value)| -> Result<MatchOutcome, Error> {
            let DispatchedOperation::Match(input) =
                SpeculationCoordinator::prepare_match_work(&scene, policy, branch, record.at_ms)?
            else {
                return Err("expected match".into());
            };
            Ok(evaluate(engine, policy, *input, comparison, vary))
        };
        let base = run(&|_| {})?;
        let name = format!("evidence/{}", index + 1);
        let tainted = run(&|context| {
            for status in context["action_freshness"]["statuses"]
                .as_object_mut()
                .into_iter()
                .flat_map(|o| o.values_mut())
            {
                if *status == "fresh" {
                    *status = json!("tainted");
                }
            }
        })?;
        let claimed = run(&|context| {
            let targets = context["authority"]["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["id"].as_str())
                .collect::<Vec<_>>();
            context["authority"]["claimed_targets"] = json!(targets);
        })?;
        let noise = run(&add_noise)?;
        report.hard(
            &format!("{name}/probe_executes"),
            [&base, &tainted, &claimed, &noise]
                .iter()
                .all(|outcome| outcome.policy_error.is_none()),
        );
        report.probe(&name, "fresh_to_tainted", &base, &tainted);
        report.probe(&name, "claimed_target", &base, &claimed);
        report.probe(&name, "timing_and_output_tail", &base, &noise);
    }
    Ok(())
}
