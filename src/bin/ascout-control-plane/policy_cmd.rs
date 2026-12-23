use std::{
    fs,
    io::{self, Read},
    path::Path,
};

use ascout::control_plane::{
    coordination::policy_eval,
    policy::{CompiledPolicy, Decision, PolicyEngine},
};
use serde_json::Value;

const HELP: &str = "\
Usage:
  ascout policy compile <policy.yaml> <artifact.json>
  ascout policy evaluate <artifact.json|policy.yaml> <[rule/]decision> <input.json|->
  ascout policy calibrate <run_dir|evidence_dir> [--json]
  ascout policy compare <run_dir|evidence_dir> --candidate <policy.yaml> [--baseline <policy.yaml>] [--rule <name>] [--json]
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
        ["calibrate", dir, flags @ ..] if flags.is_empty() || flags == ["--json"] => {
            print_report(policy_eval::calibrate(Path::new(dir))?, !flags.is_empty())?;
        }
        ["compare", dir, flags @ ..] => {
            let mut flags = flags;
            let (mut candidate, mut baseline, mut rule, mut json) = (None, None, None, false);
            while let [option, rest @ ..] = flags {
                let slot = match *option {
                    "--candidate" => &mut candidate,
                    "--baseline" => &mut baseline,
                    "--rule" => &mut rule,
                    "--json" if !json => {
                        json = true;
                        flags = rest;
                        continue;
                    }
                    _ => {
                        return Err(
                            format!("Unknown or duplicate compare option {option}\n{HELP}").into(),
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
            let candidate =
                Path::new(candidate.ok_or("compare requires --candidate <policy.yaml>")?);
            print_report(
                policy_eval::compare(Path::new(dir), candidate, baseline.map(Path::new), rule)?,
                json,
            )?;
        }
        _ => return Err(HELP.into()),
    }
    Ok(())
}

fn print_report(report: Value, json: bool) -> io::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        for classification in ["calibrated", "diagnostic"] {
            let Some(rows) = report[classification].as_array() else {
                continue;
            };
            println!("{classification}: {}", report[format!("{classification}_count")]);
            for row in rows {
                if let Some(id) = row["record_id"].as_str() {
                    println!("  {id}");
                }
                if !row["first_difference"].is_null()
                    || !row["calibration"].is_null()
                    || classification == "diagnostic"
                {
                    println!("  {}", serde_json::to_string_pretty(row)?);
                }
            }
        }
    }
    Ok(())
}
