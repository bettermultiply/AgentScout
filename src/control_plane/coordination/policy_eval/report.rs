use super::*;
use std::{collections::BTreeSet, str::FromStr};

#[derive(Clone, Copy)]
pub enum DecisionFilter {
    All,
    Admit,
    Extent,
    Effect,
    Match,
    Dispose,
}

impl FromStr for DecisionFilter {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "all" => Ok(Self::All),
            "admit" => Ok(Self::Admit),
            "extent" => Ok(Self::Extent),
            "effect" => Ok(Self::Effect),
            "match" => Ok(Self::Match),
            "dispose" => Ok(Self::Dispose),
            _ => Err("--decision must be all, admit, extent, effect, match, or dispose"),
        }
    }
}

impl DecisionFilter {
    fn includes(self, boundary: &str) -> bool {
        match self {
            Self::All => true,
            Self::Admit => boundary == "admit",
            Self::Extent => boundary == "extent",
            Self::Effect => boundary == "effect",
            Self::Match => boundary == "match",
            Self::Dispose => boundary == "dispose",
        }
    }

    fn incomplete(self, evidence: &store::Evidence) -> impl Iterator<Item = &Value> {
        evidence
            .incomplete
            .iter()
            .filter(move |row| row["boundary"].as_str().is_none_or(|b| self.includes(b)))
    }
}

pub fn calibrate(path: &Path) -> Result<Value, Error> {
    calibrate_decisions(path, DecisionFilter::All)
}

pub fn calibrate_decisions(path: &Path, filter: DecisionFilter) -> Result<Value, Error> {
    let evidence = store::Evidence::open(path)?;
    let engine = PolicyEngine::offline();
    let mut calibrated = Vec::new();
    let mut diagnostic: Vec<_> = filter.incomplete(&evidence).cloned().collect();
    let mut counts = Cohorts::default();
    for row in &diagnostic {
        counts.incomplete(row);
    }
    for record in evidence
        .records
        .values()
        .filter(|r| filter.includes(r.settlement.decision()))
    {
        let row = json!({"record_id":record.record_id,"decision":record.settlement.decision(),"settlement":record.settlement});
        let difference = classify(&evidence, &engine, record);
        counts.add(
            record.settlement.decision(),
            &[],
            Sample {
                diagnostic: difference.is_some(),
                incomplete: difference
                    .as_ref()
                    .is_some_and(|d| d["stage"] == "evidence"),
                uncovered: false,
                comparison: None,
            },
        );
        match difference {
            Some(diff) => diagnostic.push(json!({"record":row,"first_difference":diff})),
            None => calibrated.push(row),
        }
    }
    let mut report = super::report("calibrate", calibrated, diagnostic);
    report["summary"] = json!(counts);
    Ok(report)
}

#[cfg(test)]
pub fn compare(
    path: &Path,
    candidate: &Path,
    baseline: Option<&Path>,
    rule: Option<&str>,
) -> Result<Value, Error> {
    compare_decisions(
        path,
        candidate,
        baseline,
        rule,
        DecisionFilter::Dispose,
        false,
    )
}

pub fn compare_decisions(
    path: &Path,
    candidate: &Path,
    baseline: Option<&Path>,
    rule: Option<&str>,
    filter: DecisionFilter,
    holdout: bool,
) -> Result<Value, Error> {
    let evidence = store::Evidence::open(path)?;
    let engine = PolicyEngine::offline();
    let candidate = engine.compile(candidate)?;
    let baseline = baseline.map(|path| engine.compile(path)).transpose()?;
    // Keep hot workers apart across the baseline and candidate of successive cohorts.
    let baseline_engine = PolicyEngine::offline();
    let calibration_engine = PolicyEngine::offline();
    let mut calibrated = Vec::new();
    let mut diagnostic = Vec::new();
    let mut counts = Cohorts::default();
    for row in filter.incomplete(&evidence) {
        counts.incomplete(row);
        if !holdout {
            diagnostic.push(row.clone());
        }
    }
    for record in evidence
        .records
        .values()
        .filter(|r| filter.includes(r.settlement.decision()))
    {
        let rules = record_rules(record);
        if rule.is_some_and(|rule| !rules.contains(&rule)) {
            continue;
        }
        // Only validated policy declarations can become labels in the aggregate output.
        let trusted: BTreeSet<_> = evidence
            .bundle(&record.bundle)
            .into_iter()
            .flat_map(CompiledPolicy::rule_names)
            .collect();
        let rules: Vec<_> = rules
            .into_iter()
            .filter(|r| trusted.contains(r) && rule.is_none_or(|only| *r == only))
            .collect();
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
        let errors = |answers: &Answers| {
            answers
                .iter()
                .filter(|(name, _)| name.starts_with("error"))
                .count()
        };
        let uncovered = |answers: &Answers| {
            answers
                .iter()
                .any(|(name, _)| name.starts_with("compare_paths_uncovered"))
        };
        let baseline_errors = errors(&left);
        let candidate_errors = errors(&right);
        let uncovered = uncovered(&left) || uncovered(&right);
        let incomplete = calibration
            .as_ref()
            .is_some_and(|d| d["stage"] == "evidence")
            || [&left, &right]
                .iter()
                .any(|answers| answers.iter().any(|(stage, _)| stage == "error/evidence"));
        let rule_missing = [&left, &right]
            .iter()
            .any(|answers| answers.iter().any(|(stage, _)| stage == "rule_missing"));
        let diagnostic_sample = calibration.is_some() || uncovered || incomplete || rule_missing;
        counts.add(
            record.settlement.decision(),
            &rules,
            Sample {
                diagnostic: diagnostic_sample,
                uncovered,
                incomplete,
                comparison: (!uncovered && !incomplete && !rule_missing).then_some((
                    &left,
                    &right,
                    candidate_errors.saturating_sub(baseline_errors),
                )),
            },
        );
        if !holdout {
            let row = json!({"record_id":record.record_id, "decision":record.settlement.decision(),
                "first_difference":first_difference(&left, &right), "calibration":calibration,
                "baseline_errors":baseline_errors, "candidate_errors":candidate_errors,
                "compare_paths_uncovered":uncovered, "rule_missing":rule_missing,
                "baseline":left, "candidate":right});
            if diagnostic_sample {
                diagnostic.push(row);
            } else {
                calibrated.push(row);
            }
        }
    }
    if holdout {
        return Ok(json!({"mode":"holdout", "summary":counts,
            "sample_count":counts.total.calibrated.samples.saturating_add(counts.total.diagnostic.samples),
            "calibrated_count":counts.total.calibrated.samples,
            "diagnostic_count":counts.total.diagnostic.samples}));
    }
    let mut report = super::report(rule.unwrap_or("cohort"), calibrated, diagnostic);
    report["summary"] = json!(counts);
    Ok(report)
}

fn record_rules(record: &Record) -> BTreeSet<&str> {
    match &record.settlement {
        Settlement::Dispose { candidates, .. } => candidates
            .iter()
            .filter_map(|c| c.rule.as_deref())
            .collect(),
        Settlement::Action {
            boundary: ActionDecision::Admit,
            ..
        } => original(record)
            .into_iter()
            .flatten()
            .filter(|(stage, value)| {
                stage == "rule"
                    && matches!(value["status"].as_str(), Some("declarative" | "python"))
            })
            .filter_map(|(_, value)| value["name"].as_str())
            .collect(),
        Settlement::Match { rule, .. } | Settlement::Action { rule, .. } => {
            rule.as_deref().into_iter().collect()
        }
    }
}

#[derive(Default, Serialize)]
struct Cohorts {
    total: Stats,
    by_decision: BTreeMap<&'static str, Stats>,
    by_rule: BTreeMap<String, BTreeMap<&'static str, Stats>>,
}

#[derive(Clone, Copy)]
struct Sample<'a> {
    diagnostic: bool,
    uncovered: bool,
    incomplete: bool,
    comparison: Option<(&'a Answers, &'a Answers, usize)>,
}

#[derive(Default, Serialize)]
struct Stats {
    calibrated: Bucket,
    diagnostic: Bucket,
}

#[derive(Default, Serialize)]
struct Bucket {
    samples: u64,
    incomplete: u64,
    uncovered: u64,
    unchanged: u64,
    changed: u64,
    added_errors: usize,
    baseline_assets: BTreeMap<&'static str, u64>,
    candidate_assets: BTreeMap<&'static str, u64>,
}

impl Cohorts {
    fn incomplete(&mut self, row: &Value) {
        let count = row["count"].as_u64().unwrap_or(1);
        self.total.diagnostic.samples = self.total.diagnostic.samples.saturating_add(count);
        self.total.diagnostic.incomplete = self.total.diagnostic.incomplete.saturating_add(count);
        let decision = match row["boundary"].as_str() {
            Some("admit") => "admit",
            Some("extent") => "extent",
            Some("effect") => "effect",
            Some("match") => "match",
            Some("dispose") => "dispose",
            _ => "unknown",
        };
        let bucket = &mut self.by_decision.entry(decision).or_default().diagnostic;
        bucket.samples = bucket.samples.saturating_add(count);
        bucket.incomplete = bucket.incomplete.saturating_add(count);
    }

    fn add(&mut self, decision: &'static str, rules: &[&str], sample: Sample<'_>) {
        self.total.add(sample);
        self.by_decision.entry(decision).or_default().add(sample);
        for &rule in rules {
            self.by_rule
                .entry(rule.to_owned())
                .or_default()
                .entry(decision)
                .or_default()
                .add(sample);
        }
    }
}

impl Stats {
    fn add(&mut self, sample: Sample<'_>) {
        let bucket = if sample.diagnostic {
            &mut self.diagnostic
        } else {
            &mut self.calibrated
        };
        bucket.samples = bucket.samples.saturating_add(1);
        bucket.incomplete = bucket
            .incomplete
            .saturating_add(u64::from(sample.incomplete));
        bucket.uncovered += u64::from(sample.uncovered);
        if let Some((left, right, errors)) = sample.comparison {
            bucket.unchanged += u64::from(left == right);
            bucket.changed += u64::from(left != right);
            bucket.added_errors += errors;
            assets(left, &mut bucket.baseline_assets);
            assets(right, &mut bucket.candidate_assets);
        }
    }
}

fn assets(answers: &Answers, counts: &mut BTreeMap<&'static str, u64>) {
    let mut add = |label| *counts.entry(label).or_default() += 1;
    for (stage, value) in answers {
        match stage.as_str() {
            "final_disposition" => {
                for intent in value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|entry| &entry["intent"])
                {
                    for label in ["Promote", "Salvage", "Yield", "Wait", "Discard"] {
                        if intent == label || intent.get(label).is_some() {
                            add(label);
                        }
                    }
                }
            }
            "mode" => match value.as_str() {
                Some("allow") => add("allow"),
                Some("deny") => add("deny"),
                Some("block") => add("block"),
                Some("simulate") => add("simulate"),
                _ => {}
            },
            "match" => {
                for (field, label) in [
                    ("reusable_tools", "offered_reuse"),
                    ("salvageable_results", "offered_results"),
                ] {
                    for _ in value[field].as_array().into_iter().flatten() {
                        add(label);
                    }
                }
            }
            "outcome" if answers.iter().any(|(name, _)| name == "rule_order") => {
                if value.get("AdmitDeferred").is_some() {
                    add("admitted");
                    add("fork_trigger");
                } else if value.get("Admit").is_some() {
                    add("admitted");
                } else {
                    add("not_admitted");
                }
                if value.get("Defer").is_some() {
                    add("recheck");
                }
            }
            _ => {}
        }
    }
}
