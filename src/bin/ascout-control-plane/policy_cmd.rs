use std::{
    fs,
    io::{self, Read},
    path::Path,
};

use ascout::control_plane::{
    coordination::policy_eval::{self, DecisionFilter},
    policy::{CompiledPolicy, Decision, PolicyEngine},
};
use serde_json::Value;

const HELP: &str = "\
Usage:
  ascout policy compile <policy.yaml> <artifact.json>
  ascout policy evaluate <artifact.json|policy.yaml> <[rule/]decision> <input.json|->
  ascout policy calibrate <run_dir|evidence_dir> [--decision <all|admit|extent|effect|match|dispose>] [--json]
  ascout policy compare <run_dir|evidence_dir> --candidate <policy.yaml> [--baseline <policy.yaml>] [--rule <name>] [--decision <all|admit|extent|effect|match|dispose>] [--holdout] [--json]
  ascout policy check <policy.yaml> [--evidence <run_dir|evidence_dir>] [--json]
";

pub fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["-h" | "--help"] | [_, "-h" | "--help"] => print!("{HELP}"),
        ["compile", source, target] => {
            let policy = PolicyEngine::offline().compile(Path::new(source))?;
            fs::write(target, serde_json::to_vec_pretty(&policy)?)?;
            println!("{}", policy.digest());
        }
        ["evaluate", path, route, input] => {
            let engine = PolicyEngine::offline();
            let path = Path::new(path);
            let policy: CompiledPolicy = match path.extension().and_then(|ext| ext.to_str()) {
                Some("yaml" | "yml") => engine.compile(path)?,
                _ => serde_json::from_reader(fs::File::open(path)?)?,
            };
            let (rule, name) = route
                .rsplit_once('/')
                .map_or((None, *route), |(rule, name)| (Some(rule), name));
            let decision: Decision = serde_json::from_value(name.into())?;
            let reader: Box<dyn Read> = if *input == "-" {
                Box::new(io::stdin().lock())
            } else {
                Box::new(fs::File::open(input)?)
            };
            let mut bytes = Vec::new();
            reader.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 1024 * 1024 {
                return Err("Policy input exceeds 1 MiB".into());
            }
            let data = serde_json::from_slice(&bytes)?;
            println!("{}", engine.evaluate(&policy, decision, rule, &data, None)?);
        }
        [mode @ ("calibrate" | "compare" | "check"), path, flags @ ..] => {
            let mut flags = flags;
            let (mut candidate, mut baseline, mut rule, mut decision, mut evidence) =
                (None, None, None, None, None);
            let (mut json, mut holdout) = (false, false);
            while let [option, rest @ ..] = flags {
                let slot = match (*mode, *option) {
                    (_, "--json") if !json => {
                        json = true;
                        flags = rest;
                        continue;
                    }
                    ("compare", "--holdout") if !holdout => {
                        holdout = true;
                        flags = rest;
                        continue;
                    }
                    ("compare", "--candidate") => &mut candidate,
                    ("compare", "--baseline") => &mut baseline,
                    ("compare", "--rule") => &mut rule,
                    ("compare" | "calibrate", "--decision") => &mut decision,
                    ("check", "--evidence") => &mut evidence,
                    _ => {
                        return Err(
                            format!("Unknown or duplicate {mode} option {option}\n{HELP}").into(),
                        );
                    }
                };
                let [value, tail @ ..] = rest else {
                    return Err(format!("Missing value for {option}").into());
                };
                if slot.is_some() || value.starts_with("--") {
                    return Err(format!("Invalid value for {option}").into());
                }
                *slot = Some(*value);
                flags = tail;
            }
            let path = Path::new(path);
            let decision = decision.map(str::parse).transpose()?;
            let report = match *mode {
                "calibrate" => {
                    policy_eval::calibrate_decisions(path, decision.unwrap_or(DecisionFilter::All))?
                }
                "compare" => {
                    let result = policy_eval::compare_decisions(
                        path,
                        Path::new(candidate.ok_or("compare requires --candidate <policy.yaml>")?),
                        baseline.map(Path::new),
                        rule,
                        decision.unwrap_or(DecisionFilter::Dispose),
                        holdout,
                    );
                    if holdout {
                        result.map_err(|_| "Holdout comparison failed; validate the evidence and policy files separately")?
                    } else {
                        result?
                    }
                }
                _ => policy_eval::check(path, evidence.map(Path::new))?,
            };
            let failed = *mode == "check" && report["passed"] != true;
            print_report(&mut io::stdout().lock(), &report, json)?;
            if failed {
                return Err("Policy check failed".into());
            }
        }
        _ => return Err(HELP.into()),
    }
    Ok(())
}

fn print_report(out: &mut impl io::Write, report: &Value, json: bool) -> io::Result<()> {
    if json || report["mode"] == "check" {
        return writeln!(out, "{}", serde_json::to_string_pretty(report)?);
    }
    if report["mode"] == "holdout" {
        writeln!(out, "Holdout summary (aggregate only)")?;
    }
    if let Some(summary) = report.get("summary") {
        writeln!(out, "{}", serde_json::to_string_pretty(summary)?)?;
    }
    for classification in ["calibrated", "diagnostic"] {
        let Some(rows) = report[classification].as_array() else {
            continue;
        };
        writeln!(
            out,
            "{classification}: {}",
            report[format!("{classification}_count")]
        )?;
        for row in rows {
            if let Some(id) = row["record_id"].as_str() {
                writeln!(out, "  {id}")?;
            }
            if !row["first_difference"].is_null()
                || !row["calibration"].is_null()
                || classification == "diagnostic"
            {
                writeln!(out, "  {}", serde_json::to_string_pretty(row)?)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holdout_text_and_json_hide_unreadable_record_payloads() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("policy_bundle.json"),
            r#"{"format":1,"bundles":{}}"#,
        )
        .unwrap();
        fs::write(dir.path().join("records.jsonl"), concat!(
            "{\"state\":\"incomplete\",\"boundary\":\"admit\",\"record_id\":\"private-record\",",
            "\"reason\":\"private-command private-branch secret-sentinel\"}\n")).unwrap();
        let policy = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml");
        let report = policy_eval::compare_decisions(
            dir.path(),
            &policy,
            None,
            None,
            DecisionFilter::All,
            true,
        )
        .unwrap();
        assert_eq!(
            report["summary"]["by_decision"]["admit"]["diagnostic"]["incomplete"],
            1
        );
        for json in [false, true] {
            let mut bytes = Vec::new();
            print_report(&mut bytes, &report, json).unwrap();
            let text = String::from_utf8(bytes).unwrap();
            for forbidden in [
                "record_id",
                "private-record",
                "private-command",
                "private-branch",
                "secret-sentinel",
                "first_difference",
            ] {
                assert!(!text.contains(forbidden), "{text}");
            }
        }
    }
}
