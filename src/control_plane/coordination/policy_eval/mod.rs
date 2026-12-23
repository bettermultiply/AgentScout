//! Frozen settlement facts are replayed through the live coordinator, without a Runtime.
mod store;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, io, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::controller::{DispatchedOperation, OverlapCheck};
use super::{CompiledPolicy, ControlOperation, ControlResult, Runtime, SpeculationCoordinator};
use crate::control_plane::{
    policy::PolicyEngine,
    speculative_tree::{MatchOutcome, SpeculativeTree},
};
use crate::protocol::contract::{Operation, OperationResult, PathComparison, ResultStatus};

pub(super) use store::{Capture, EvidenceWriter};

type Error = Box<dyn std::error::Error>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Comparison {
    NotCalled,
    Failed {
        request: CompareRequest,
        error: String,
    },
    Answered {
        request: CompareRequest,
        response: Box<OperationResult>,
    },
    Replayed {
        paths: PathComparison,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CompareRequest {
    target_environment_id: String,
    source_environment_id: String,
    files: Vec<String>,
    dirs: Vec<String>,
}

impl Comparison {
    pub(super) fn query(runtime: &dyn Runtime, check: OverlapCheck) -> Self {
        let request = CompareRequest {
            target_environment_id: check.target_environment_id,
            source_environment_id: check.source_environment_id,
            files: check.files,
            dirs: check.dirs,
        };
        match runtime.call(
            &request.target_environment_id,
            Operation::ComparePaths {
                source_environment_id: request.source_environment_id.clone(),
                files: request.files.clone(),
                dirs: request.dirs.clone(),
            },
        ) {
            Ok(response) => Self::Answered {
                request,
                response: Box::new(response),
            },
            Err(error) => Self::Failed {
                request,
                error: error.to_string(),
            },
        }
    }

    pub(super) fn paths(&self) -> Option<PathComparison> {
        match self {
            Self::Answered { request, response } if response.status == ResultStatus::Completed => {
                let mut paths = response.filesystem.as_ref()?.path_comparison.clone()?;
                paths.unchanged_files.retain(|p| request.files.contains(p));
                paths.unchanged_dirs.retain(|p| request.dirs.contains(p));
                Some(paths)
            }
            Self::Replayed { paths } => Some(paths.clone()),
            _ => None,
        }
    }

    fn replay(&self, check: OverlapCheck) -> Self {
        let Self::Answered { request, .. } = self else {
            return Self::NotCalled;
        };
        if request.target_environment_id != check.target_environment_id
            || request.source_environment_id != check.source_environment_id
        {
            return Self::NotCalled;
        }
        let Some(mut paths) = self.paths() else {
            return Self::NotCalled;
        };
        // Missing coverage for newly requested paths is fail-closed: only positives
        // for paths queried in both runs are reusable.
        paths.unchanged_files.retain(|p| check.files.contains(p));
        paths.unchanged_dirs.retain(|p| check.dirs.contains(p));
        Self::Replayed { paths }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct SettlementTrace {
    pub comparisons: BTreeMap<String, Comparison>,
    pub answers: Vec<(String, Value)>,
}

impl SettlementTrace {
    pub fn stage(&mut self, name: impl Into<String>, answer: Value) {
        self.answers.push((name.into(), answer));
    }

    pub fn finish(&mut self, result: &Result<ControlResult, String>) {
        if let Err(error) = result {
            self.stage("error", json!(error));
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
enum Settlement {
    Match {
        branch: String,
        chance: Option<String>,
        rule: Option<String>,
    },
    Dispose {
        parent: String,
        candidates: Vec<Candidate>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Candidate {
    branch: String,
    chance: Option<String>,
    rule: Option<String>,
    match_record: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    record_id: String,
    run_id: String,
    task_id: String,
    work_id: u64,
    at_ms: u64,
    settlement: Settlement,
    bundle: String,
    status: RecordStatus,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum RecordStatus {
    Complete {
        scene: String,
        comparisons: BTreeMap<String, Comparison>,
        answers: Vec<(String, Value)>,
    },
    Incomplete {
        reason: String,
    },
}

fn replay_one(
    engine: &PolicyEngine,
    policy: &CompiledPolicy,
    record: &Record,
    work: Result<DispatchedOperation, String>,
) -> (Result<ControlResult, String>, SettlementTrace) {
    let coordinator = SpeculationCoordinator::offline();
    let result = work.and_then(|work| {
        coordinator.settle(policy, engine, work, |key, check| {
            let comparison = match &record.status {
                RecordStatus::Complete { comparisons, .. } => comparisons.get(key),
                _ => None,
            };
            comparison.map_or(Comparison::NotCalled, |answer| answer.replay(check))
        })
    });
    let mut trace = coordinator.settlement_trace.into_inner().unwrap();
    trace.finish(&result);
    (result, trace)
}

fn replay_match(
    evidence: &store::Evidence,
    engine: &PolicyEngine,
    policy: &CompiledPolicy,
    record: &Record,
) -> Result<(MatchOutcome, SettlementTrace), Error> {
    let Settlement::Match { branch, .. } = &record.settlement else {
        return Err("not a match record".into());
    };
    let scene = evidence.scene(record)?;
    let work = SpeculationCoordinator::prepare_match_work(&scene, policy, branch, record.at_ms);
    let (outcome, trace) = replay_one(engine, policy, record, work);
    let outcome = match outcome {
        Ok(ControlResult::Match(outcome)) => outcome,
        Err(error) => MatchOutcome::failed(error),
        _ => return Err("unexpected match result".into()),
    };
    Ok((outcome, trace))
}

fn first_difference(expected: &[(String, Value)], actual: &[(String, Value)]) -> Option<Value> {
    (0..expected.len().max(actual.len())).find_map(|i| {
        let (left, right) = (expected.get(i), actual.get(i));
        (left != right).then(|| {
            json!({
                "stage": left.or(right).map(|(stage, _)| stage), "expected": left, "actual": right,
            })
        })
    })
}

fn original(record: &Record) -> Result<&[(String, Value)], Error> {
    match &record.status {
        RecordStatus::Complete { answers, .. } => Ok(answers),
        RecordStatus::Incomplete { reason } => Err(reason.clone().into()),
    }
}

fn replay(
    evidence: &store::Evidence,
    engine: &PolicyEngine,
    policy: &CompiledPolicy,
    record: &Record,
    rule: Option<&str>,
    calibration: bool,
) -> Result<(Vec<(String, Value)>, Option<Value>), Error> {
    let Settlement::Dispose { parent, candidates } = &record.settlement else {
        return Ok((
            replay_match(evidence, engine, policy, record)?.1.answers,
            None,
        ));
    };
    let mut scene = evidence.scene(record)?;
    let mut answers = Vec::new();
    let mut entries = Vec::new();
    let mut first = None;
    for entry in candidates
        .iter()
        .filter(|e| rule.is_none_or(|rule| e.rule.as_deref() == Some(rule)))
    {
        let reference = entry
            .match_record
            .as_ref()
            .and_then(|id| evidence.records.get(id))
            .ok_or_else(|| format!("missing effective match for {}", entry.branch))?;
        if !matches!(&reference.settlement, Settlement::Match { branch, .. } if branch == &entry.branch)
            || reference.task_id != record.task_id
            || reference.bundle != record.bundle
        {
            return Err(format!("unrelated match record for {}", entry.branch).into());
        }
        let (outcome, trace) = replay_match(evidence, engine, policy, reference)?;
        if calibration
            && first.is_none()
            && let Some(mut diff) = first_difference(original(reference)?, &trace.answers)
        {
            diff["branch_id"] = json!(entry.branch);
            first = Some(diff);
        }
        answers.extend(
            trace
                .answers
                .into_iter()
                .map(|(stage, value)| (format!("{stage}/{}", entry.branch), value)),
        );
        scene.cache_match(&entry.branch, outcome);
        entries.push(entry.branch.clone());
    }
    let work = SpeculationCoordinator::prepare_dispose(
        policy,
        &scene,
        parent,
        &entries,
        record.at_ms,
        rule.is_some(),
    )
    .map(|input| DispatchedOperation::Dispose(Box::new(input)))
    .map_err(|error| error.to_string());
    let (_, mut trace) = replay_one(engine, policy, record, work);
    if rule.is_some() {
        trace
            .answers
            .retain(|(stage, _)| stage != "physical_pruning");
    }
    let difference = first.or_else(|| {
        calibration
            .then(|| {
                original(record)
                    .ok()
                    .and_then(|expected| first_difference(expected, &trace.answers))
            })
            .flatten()
    });
    answers.append(&mut trace.answers);
    Ok((answers, difference))
}

fn classify(evidence: &store::Evidence, engine: &PolicyEngine, record: &Record) -> Option<Value> {
    let result = (|| -> Result<_, Error> {
        let expected = original(record)?;
        if let Settlement::Dispose { candidates, .. } = &record.settlement
            && let Some((stage, _)) = expected.first()
            && stage == "candidate_order"
        {
            let metadata = [(
                stage.clone(),
                json!(candidates.iter().map(|c| &c.branch).collect::<Vec<_>>()),
            )];
            if let Some(difference) = first_difference(&expected[..1], &metadata) {
                return Ok(Some(difference));
            }
        }
        let policy = evidence.bundle(&record.bundle)?;
        let (actual, difference) = replay(evidence, engine, policy, record, None, true)?;
        Ok(match record.settlement {
            Settlement::Match { .. } => first_difference(expected, &actual),
            Settlement::Dispose { .. } => difference,
        })
    })();
    result.unwrap_or_else(|error| Some(json!({"stage": "evidence", "reason": error.to_string()})))
}

pub fn calibrate(path: &Path) -> Result<Value, Error> {
    let evidence = store::Evidence::open(path)?;
    let engine = PolicyEngine::offline();
    let mut calibrated = Vec::new();
    let mut diagnostic = evidence.incomplete.clone();
    for record in evidence.records.values() {
        let row = json!({"record_id":record.record_id,"settlement":record.settlement});
        match classify(&evidence, &engine, record) {
            Some(diff) => diagnostic.push(json!({"record":row,"first_difference":diff})),
            None => calibrated.push(row),
        }
    }
    Ok(report("calibrate", calibrated, diagnostic))
}

pub fn compare(
    path: &Path,
    candidate: &Path,
    baseline: Option<&Path>,
    rule: Option<&str>,
) -> Result<Value, Error> {
    let evidence = store::Evidence::open(path)?;
    let engine = PolicyEngine::offline();
    let candidate = engine.compile(candidate)?;
    let baseline = baseline.map(|path| engine.compile(path)).transpose()?;
    // Keep hot workers apart across the baseline and candidate of successive cohorts.
    let baseline_engine = PolicyEngine::offline();
    let calibration_engine = PolicyEngine::offline();
    let mut calibrated = Vec::new();
    let mut diagnostic = evidence.incomplete.clone();
    for record in evidence.records.values() {
        let Settlement::Dispose { candidates, .. } = &record.settlement else {
            continue;
        };
        if rule.is_some_and(|rule| {
            !candidates
                .iter()
                .any(|entry| entry.rule.as_deref() == Some(rule))
        }) {
            continue;
        }
        let calibration = classify(&evidence, &calibration_engine, record);
        let compute = |engine: &PolicyEngine, policy: Result<&CompiledPolicy, Error>| match policy
            .and_then(|policy| replay(&evidence, engine, policy, record, rule, false).map(|r| r.0))
        {
            Ok(value) => value,
            Err(error) => vec![("error/evidence".to_owned(), json!(error.to_string()))],
        };
        let left = compute(
            &baseline_engine,
            baseline
                .as_ref()
                .map(Ok)
                .unwrap_or_else(|| evidence.bundle(&record.bundle)),
        );
        let right = compute(&engine, Ok(&candidate));
        let errors = |answers: &[(String, Value)]| {
            answers
                .iter()
                .filter(|(name, _)| name.starts_with("error"))
                .count()
        };
        let row = json!({"record_id":record.record_id, "first_difference":first_difference(&left, &right),
            "calibration":calibration, "baseline_errors":errors(&left), "candidate_errors":errors(&right),
            "baseline":left, "candidate":right});
        if calibration.is_some() {
            diagnostic.push(row);
        } else {
            calibrated.push(row);
        }
    }
    Ok(report(rule.unwrap_or("cohort"), calibrated, diagnostic))
}

fn report(mode: &str, calibrated: Vec<Value>, diagnostic: Vec<Value>) -> Value {
    json!({"mode":mode,"calibrated_count":calibrated.len(),"diagnostic_count":diagnostic.len(),
           "calibrated":calibrated,"diagnostic":diagnostic})
}
