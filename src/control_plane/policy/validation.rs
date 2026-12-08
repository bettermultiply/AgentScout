
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Component, Path};

use serde_json::Value;
use yaml_rust2::scanner::{Scanner, TokenType};

use super::compile::{Binding, CANDIDATE_FIELDS, EffectBinding, ExtentBinding, MatchBinding, PredictBinding, SelectBinding};
use crate::control_plane::gateway::agent::protocol::ActionKind;
use super::compile::PolicyMetric;
use super::decision::{ContextField, Decision};

pub(super) fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}


pub(super) fn require(condition: bool, message: &str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(invalid(message))
    }
}

pub(super) fn read_limited(file: File, limit: usize) -> io::Result<Vec<u8>> {
    require(file.metadata()?.is_file(), "source must be a regular file")?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    require(bytes.len() <= limit, "file exceeds Policy size limit")?;
    Ok(bytes)
}

pub(super) fn source_path(name: &str) -> io::Result<()> {
    require(
        !name.is_empty()
            && name
                .split('/')
                .all(|s| !s.is_empty() && s != "." && s != ".."),
        "source path must be a normalized relative path",
    )?;
    require(
        Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "source path escapes Policy directory",
    )?;
    require(
        !name.contains(['\\', '\0']) && name.is_ascii(),
        "source path must be ASCII without backslash or NUL",
    )?;
    if name.ends_with(".py") {
        for part in name.trim_end_matches(".py").split('/') {
            require(identifier(part), "Python module paths must be identifiers")?;
            require(
                ![
                    "sys",
                    "os",
                    "json",
                    "inspect",
                    "resource",
                    "ctypes",
                    "importlib",
                    "site",
                    "builtins",
                    "encodings",
                ]
                .contains(&part),
                "source shadows an execution module",
            )?;
        }
    }
    Ok(())
}

pub(super) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
}

pub(super) fn open_source(root: &File, name: &str) -> io::Result<File> {
    let mut directory = root.try_clone()?;
    let parts: Vec<_> = name.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        let part = std::ffi::CString::new(*part).map_err(invalid)?;
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        if index + 1 != parts.len() {
            flags |= libc::O_DIRECTORY;
        }
        let fd = unsafe { libc::openat(directory.as_raw_fd(), part.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}

pub(super) fn parse_yaml<T: serde::de::DeserializeOwned>(text: &str) -> io::Result<T> {
    let mut scanner = Scanner::new(text.chars());
    let mut depth = 0_usize;
    for token in scanner.by_ref() {
        match token.1 {
            TokenType::Alias(_)
            | TokenType::Anchor(_)
            | TokenType::Tag(_, _)
            | TokenType::TagDirective(_, _)
            | TokenType::VersionDirective(_, _) => {
                return Err(invalid(
                    "YAML anchors, aliases, tags and directives are not supported",
                ));
            }
            TokenType::BlockSequenceStart
            | TokenType::BlockMappingStart
            | TokenType::FlowSequenceStart
            | TokenType::FlowMappingStart => {
                depth += 1;
                require(depth <= 32, "YAML nesting exceeds 32")?;
            }
            TokenType::BlockEnd | TokenType::FlowSequenceEnd | TokenType::FlowMappingEnd => {
                depth = depth.saturating_sub(1)
            }
            _ => {}
        }
    }
    if let Some(error) = scanner.get_error() {
        return Err(invalid(error));
    }
    // serde_yaml::Value rejects duplicate keys (including inside configuration).
    let value: serde_yaml::Value = serde_yaml::from_str(text).map_err(invalid)?;
    fn walk(value: &serde_yaml::Value) -> io::Result<()> {
        match value {
            serde_yaml::Value::Mapping(map) => {
                for (key, value) in map {
                    require(
                        key.as_str().is_some_and(|k| k != "<<"),
                        "YAML keys must be strings; merge keys are forbidden",
                    )?;
                    walk(value)?;
                }
            }
            serde_yaml::Value::Sequence(items) => {
                for item in items {
                    walk(item)?;
                }
            }
            serde_yaml::Value::Number(n) => require(
                n.as_i64().is_some()
                    || (n.as_u64().is_none() && n.as_f64().is_some_and(f64::is_finite)),
                "invalid YAML number",
            )?,
            serde_yaml::Value::Tagged(_) => return Err(invalid("YAML tags are forbidden")),
            _ => {}
        }
        Ok(())
    }
    walk(&value)?;
    serde_yaml::from_value(value).map_err(invalid)
}

pub(super) fn check_json(value: &Value, depth: usize) -> io::Result<()> {
    require(depth <= 32, "JSON nesting exceeds 32")?;
    match value {
        Value::Array(items) => {
            for item in items {
                check_json(item, depth + 1)?;
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                check_json(item, depth + 1)?;
            }
        }
        Value::Number(n) => require(
            n.as_i64().is_some()
                || (n.as_u64().is_none() && n.as_f64().is_some_and(f64::is_finite)),
            "numbers must be signed 64-bit integers or finite floats",
        )?,
        _ => {}
    }
    Ok(())
}

pub(super) fn model_id(id: &str) -> bool {
    id.split_once('/').is_some_and(|(provider, model)| {
        !provider.is_empty() && !model.is_empty()
            && !id.chars().any(|c| c.is_whitespace() || c.is_control())
    })
}

pub(super) fn validate_model_grant(grant: &super::PolicyModelGrant) -> io::Result<()> {
    require(
        !grant.decisions.is_empty()
            && grant.decisions.iter().collect::<BTreeSet<_>>().len() == grant.decisions.len(),
        "policy_model_grant decisions must be nonempty and unique",
    )?;
    require(
        !grant.models.is_empty() && grant.models.iter().all(|id| model_id(id)),
        "policy_model_grant models must use provider/model format",
    )?;
    require((1..=16).contains(&grant.max_requests), "invalid policy_model_grant max_requests")?;
    require((100..=300_000).contains(&grant.timeout_ms), "invalid policy_model_grant timeout_ms")
}

pub(super) fn validate_binding(
    decision: Decision,
    binding: &Binding,
    files: &BTreeMap<String, String>,
) -> io::Result<()> {
    match binding {
        Binding::Predict(PredictBinding::Draft { draft }) => {
            check_json(draft, 0)?;
            require(draft.get("payload").is_none() && valid_proposal(draft, false), "invalid predict.draft")?;
        }
        Binding::Predict(PredictBinding::Python(binding)) => {
            let options = &binding.options;
            require(options.defaults.keys().all(|key| CANDIDATE_FIELDS.contains(&key.as_str()))
                && valid_candidate_fields(&serde_json::to_value(&options.defaults)?, false), "invalid predict.defaults")?;
        }
        Binding::Match(MatchBinding::Python(binding)) => {
            require(binding.options.outcome.as_deref().is_none_or(|outcome| outcome == "tool_output"), "invalid outcome projection")?;
        }
        Binding::Extent(extent) => {
            let limits = extent.limits();
            require(limits.max_steps.is_none_or(|steps| (1..=(1u64 << 53) - 1).contains(&steps)),
                "extent.max_steps must be a positive safe integer")?;
            require(limits.stop_at.is_none_or(|phase| matches!(phase, ActionKind::ModelInference | ActionKind::ToolExecution)),
                "invalid extent.stop_at")?;
            require(matches!(extent, ExtentBinding::Python(_)) || limits.max_steps.is_some() || limits.stop_at.is_some(),
                "declarative extent requires max_steps or stop_at")?;
        }
        Binding::Effect(EffectBinding::Builtin(options) | EffectBinding::Python(super::compile::WithPython { options, .. })) => {
            require(options.tools.keys().all(|name| !name.trim().is_empty()), "invalid effect tool name")?;
        }
        _ => {}
    }
    let Some(binding) = binding.python() else { return Ok(()) };
    require(
        files.contains_key(&binding.file) && binding.file.ends_with(".py"),
        "entry file must be a declared Python file",
    )?;
    require(
        identifier(&binding.function),
        "function must be a top-level identifier",
    )?;
    require(
        binding.history.as_ref().is_none_or(|history| {
            decision.allows_optional_field(ContextField::History)
                && history.mode == "transcript_tail"
                && (1..=64).contains(&history.max_entries)
        }),
        "invalid history projection",
    )?;
    let mut seen = BTreeSet::new();
    for input in &binding.inputs {
        let field = ContextField::parse_input(input);
        require(
            field.is_some_and(|f| decision.allows_optional_field(f)) && seen.insert(input),
            "unknown or duplicate optional input",
        )?;
    }
    let parents: Vec<_> = binding.file.split('/').collect();
    for index in 1..parents.len() {
        require(
            files.contains_key(&format!("{}/__init__.py", parents[..index].join("/"))),
            "Python packages must declare __init__.py",
        )?;
    }
    check_json(&serde_json::to_value(&binding.policy_config)?, 0)
}

pub(super) fn validate_data(
    decision: Decision,
    binding: &Binding,
    metrics: &[PolicyMetric],
    data: &Value,
) -> io::Result<()> {
    check_json(data, 0)?;
    if decision == Decision::OnTaskEnd {
        return require(data["task"].is_object() && data["authority_actions"].is_array()
            && data["speculations"].is_array() && data["meta"].is_object(), "invalid on_task_end payload");
    }
    let inputs = binding.inputs();
    let map = data
        .as_object()
        .ok_or_else(|| invalid("Decision data must be an object"))?;
    let required = decision.required_subject_fields();
    require(
        required.iter().all(|k| map.contains_key(*k)),
        "missing Decision input",
    )?;
    require(
        map.keys().all(|k| required.contains(&k.as_str())),
        "input is outside this Decision's declared data",
    )?;

    let ctx = data["context"]
        .as_object()
        .ok_or_else(|| invalid("context must be an object"))?;

    // Every declared optional input must be present under context.
    for input in inputs {
        let Some(field) = ContextField::parse_input(input) else {
            return Err(invalid("invalid declared optional input"));
        };
        require(ctx.contains_key(field.as_str()), "missing Decision input")?;
    }

    // Every key present in context must be allowed by this Decision's contract.
    let enabled_metrics: BTreeSet<ContextField> = metrics
        .iter()
        .copied()
        .map(ContextField::from_metric)
        .collect();
    let scoped = decision.scoped_context_fields();
    for (key, value) in ctx {
        if scoped.contains(&key.as_str()) {
            continue;
        }
        let Some(field) = ContextField::from_key(key) else {
            return Err(invalid("input is outside this Decision's declared data"));
        };
        let allowed = decision.has_default_field(field)
            || (decision.allows_optional_field(field)
                && (inputs.iter().any(|i| i == field.input_path())
                    || enabled_metrics.contains(&field)));
        require(allowed, "input is outside this Decision's declared data")?;
        if field == ContextField::ActiveTime {
            require(
                value.as_f64().is_some_and(|n| n >= 0.0),
                "active_time must be nonnegative seconds",
            )?;
        }
        if matches!(
            field,
            ContextField::ResourceCounters
                | ContextField::ResultFacts
                | ContextField::SemanticFacts
                | ContextField::ActionCounts
                | ContextField::ActionWrites
                | ContextField::ActionReads
                | ContextField::ActionNetAccesses
                | ContextField::ToolLatency
                | ContextField::InferenceLoad
                | ContextField::UserTask
                | ContextField::PolicyState
                | ContextField::AuthoritySuffix
        ) {
            require(value.is_object(), &format!("context.{key} must be an object"))?;
        }
    }

    match decision {
        Decision::AdmitCheck => {
            require(data["op"]["kind"].is_string(), "op must contain kind")?;
            if let Some(insp) = ctx.get("inspection") {
                require(insp == "verification_suffix", "invalid admit.check inspection")?;
            }
        }
        Decision::Extent => {
            let progress = data["progress"]
                .as_object()
                .ok_or_else(|| invalid("progress must be an object"))?;
            require(
                progress.get("steps_completed").and_then(Value::as_i64).is_some_and(|v| v >= 0)
                    && progress.get("phase").is_some_and(Value::is_string),
                "invalid process progress",
            )?;
        }
        Decision::Select => {
            let Binding::Select(select) = binding else { unreachable!("select binding") };
            ids(&data["pending_chances"], "chance_id")?;
            if select.max_active_candidates().is_some() {
                require(
                    nonnegative_usize(&data["context"]["scheduling"]["active_candidate_count"]).is_some(),
                    "select requires a nonnegative active_candidate_count",
                )?;
            }
            if matches!(select, SelectBinding::Builtin { .. }) {
                require(
                    data["pending_chances"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|chance| nonnegative_usize(&chance["assumption_depth"]).is_some()),
                    "declarative select requires a nonnegative assumption_depth",
                )?;
            }
        }
        Decision::Rebalance => {
            let active = ids(&data["active"], "branch_id")?;
            let paused = ids(&data["paused"], "branch_id")?;
            require(
                active.is_disjoint(&paused),
                "Branch cannot be both active and paused",
            )?;
        }
        Decision::Predict => {
            require(
                data["assumption_set"].as_array().is_some_and(|a| {
                    let mut seen = BTreeSet::new();
                    a.iter().all(|v| {
                        v.as_object().is_some_and(|item| {
                            item.len() == 2
                                && item["chance_id"].is_string()
                                && item["proposal_id"].is_string()
                                && seen.insert((
                                    item["chance_id"].as_str().unwrap_or_default(),
                                    item["proposal_id"].as_str().unwrap_or_default(),
                                ))
                        })
                    })
                }),
                "assumption_set must contain unique (chance_id, proposal_id) references",
            )?;
        }
        Decision::Launch => require(
            data["candidates"].is_array(),
            "candidates must be an array",
        )?,
        Decision::Dispose => require(
            data["resolution"].as_str().is_some_and(|r| {
                [
                    "accepted",
                    "rejected",
                    "indeterminate",
                    "error",
                    "cancelled",
                    "preempted",
                    "extent_reached",
                    "failed",
                ]
                .contains(&r)
            }),
            "unknown resolution",
        )?,
        _ => {}
    }
    for &key in required {
        if ![
            "pending_chances",
            "active",
            "paused",
            "candidates",
            "assumption_set",
            "resolution",
        ]
        .contains(&key)
        {
            require(
                data[key].is_object() || (key == "evidence" && data[key].is_null()),
                &format!("{key} must be an object"),
            )?;
        }
    }
    Ok(())
}

pub(super) fn nonnegative_usize(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok()
}

pub(super) fn evaluation_result<'a>(data: &Value, output: &'a mut Value) -> io::Result<&'a mut Value> {
    if let Some(patch) = output.get("policy_state_patch") {
        require(data["context"].get("policy_state").is_some_and(Value::is_object), "Decision has no Policy state")?;
        require(patch.as_object().is_some_and(|patch| !patch.contains_key("delivered_results")),
            "policy_state_patch must be an object and cannot update delivered_results")?;
        require(output.as_object().is_some_and(|fields| fields.len() == 2), "invalid Policy result envelope")?;
        output.get_mut("result").ok_or_else(|| invalid("missing Policy result"))
    } else {
        Ok(output)
    }
}

pub(super) fn validate_result(decision: Decision, data: &Value, result: &Value) -> io::Result<()> {
    let valid = match decision {
        Decision::OnTaskEnd => result.is_null() || result.is_object(),
        Decision::AdmitCheck if data["context"]["inspection"] == "verification_suffix" => {
            result.is_null() || result.is_boolean() || result.as_object().is_some_and(|fields| {
                fields.len() == 3 && ["prefix", "separator", "verification"].iter().all(|key| result[*key].is_string())
            })
        }
        Decision::AdmitCheck => {
            result.is_boolean()
                || result.as_object().is_some_and(|fields| {
                    let Some(admitted) = fields.get("admit").and_then(Value::as_bool) else {
                        return false;
                    };
                    let recheck_ok = match fields.get("recheck_after_ms") {
                        None | Some(Value::Null) => true,
                        Some(v) => !admitted && v.as_u64().is_some(),
                    };
                    let allowed_len = 1 + usize::from(fields.contains_key("recheck_after_ms"));
                    recheck_ok && fields.len() == allowed_len
                })
        }
        Decision::Launch => result.is_boolean(),
        Decision::Extent => result
            .as_str()
            .is_some_and(|v| ["stop", "continue"].contains(&v)),
        Decision::Select => {
            let candidates = ids(&data["pending_chances"], "chance_id")?;
            let selected = result
                .as_array()
                .ok_or_else(|| invalid("select must return an array"))?;
            let mut seen = BTreeSet::new();
            selected.iter().all(|v| {
                v.as_str()
                    .is_some_and(|id| candidates.contains(id) && seen.insert(id))
            })
        }
        Decision::Rebalance => {
            let mut candidates = ids(&data["active"], "branch_id")?;
            candidates.extend(ids(&data["paused"], "branch_id")?);
            let actions = result
                .as_array()
                .ok_or_else(|| invalid("rebalance must return an array"))?;
            let mut seen = BTreeSet::new();
            actions.iter().all(|v| {
                v.as_object().is_some_and(|m| m.len() == 2)
                    && v["branch_id"]
                        .as_str()
                        .is_some_and(|id| candidates.contains(id) && seen.insert(id))
                    && v["action"]
                        .as_str()
                        .is_some_and(|a| ["pause", "resume", "preempt"].contains(&a))
            })
        }
        Decision::Predict => {
            (result["generation"] == "batch"
                    && result.as_object().is_some_and(|m| m.keys().all(|key| {
                        ["generation", "proposals"].contains(&key.as_str())
                    }))
                    && result["proposals"].as_array().is_some_and(|items| {
                        !items.is_empty() && items.iter().all(|proposal| valid_proposal(proposal, true))
                    }))
                || (result["abstain"] == true && result.as_object().is_some_and(|m| {
                    m.keys().all(|k| ["abstain", "reason"].contains(&k.as_str()))
                        && result.get("reason").is_none_or(Value::is_string)
                }))
        }
        Decision::Effect => {
            if data["effect"]["kind"] == "action_effect_held" {
                return require(serde_json::from_value::<crate::control_plane::gateway::agent::protocol::ActionEffectResolution>(result.clone()).is_ok(), "invalid action effect resolution");
            }
            result.as_object().is_some_and(|m| m.keys().all(|k| ["mode", "reason"].contains(&k.as_str())))
                && result.get("reason").is_none_or(Value::is_string)
                && result["mode"].as_str().is_some_and(|s| {
                    ["block", "deny", "allow", "default", "stage", "simulate"].contains(&s)
                })
        }
        Decision::Match => {
            let facts_valid = data["context"].as_object().is_some_and(|context| {
                ["operation_id", "authority", "candidate"]
                    .iter()
                    .all(|key| context.get(*key).is_some())
            });
            facts_valid
                && result
                    .as_object()
                    .is_some_and(|m| m.keys().all(|k| ["verdict", "score", "details"].contains(&k.as_str())))
                && result["verdict"].as_str().is_some_and(|v| {
                    ["compatible", "incompatible", "indeterminate", "error"].contains(&v)
                })
                && result.get("score").is_none_or(|v| v.is_number())
                && result.get("details").is_none_or(Value::is_object)
        }
        Decision::Dispose => {
            result.as_object().is_some_and(|m| m.len() == 1)
                && result["actions"].as_array().is_some_and(|actions| {
                    if actions.is_empty() {
                        return data["resolution"].as_str().is_some_and(|r| {
                            ["indeterminate", "error", "extent_reached"].contains(&r)
                        });
                    }
                    let resolution = &data["resolution"];
                    let discard = json_discard();
                    let first = &actions[0];
                    match first["intent"].as_str() {
                        Some("Promote") => resolution == "accepted" && actions.len() == 1
                            && first.as_object().unwrap().keys().all(|key| ["intent", "notification"].contains(&key.as_str()))
                            && first.get("notification").is_none_or(nonblank),
                        Some("Salvage") => valid_partial(first)
                            && (actions[1..] == [discard]
                                || resolution == "accepted" && actions.len() == 1),
                        Some("Yield") => actions.len() == 1 && valid_partial(first),
                        Some("Discard") => actions == &[discard],
                        _ => false,
                    }
                })
        }
    };
    require(
        valid,
        &format!(
            "invalid or currently unsupported {} result",
            decision.as_str()
        ),
    )
}
fn json_discard() -> Value {
    serde_json::json!({"intent": "Discard"})
}

fn nonblank(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn valid_proposal(value: &Value, nullable: bool) -> bool {
    value.as_object().is_some_and(|fields| fields.keys().all(|key|
        ["payload", "provenance", "model", "thinking", "candidate_guidance", "allow_promote", "environment_base"].contains(&key.as_str())))
        && value.get("payload").map_or_else(|| ["model", "thinking", "candidate_guidance"].iter().any(|key| value.get(*key).is_some()), |payload| !payload.is_null())
        && value.get("allow_promote").is_none_or(Value::is_boolean)
        && match value.get("environment_base").map(Value::as_str) {
            None | Some(Some("parent")) => true,
            Some(Some("initial")) => value["allow_promote"] == false,
            _ => false,
        }
        && value.get("provenance").is_none_or(|provenance| {
            provenance.as_object().is_some_and(|fields| fields.iter().all(|(key, value)| match key.as_str() {
                "source" | "label" => nonblank(value),
                "confidence" => value.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)),
                "extra" => value.is_object(),
                _ => false,
            }))
        })
        && valid_candidate_fields(value, nullable)
}

fn valid_candidate_fields(value: &Value, nullable: bool) -> bool {
    let valid_text = |text: &Value| (nullable && text.is_null()) || nonblank(text);
    value.get("model").is_none_or(valid_text)
        && value.get("thinking").is_none_or(|level| {
            (nullable && level.is_null())
                || matches!(level.as_str(), Some("off" | "minimal" | "low" | "medium" | "high" | "xhigh"))
        })
        && value.get("candidate_guidance").is_none_or(valid_text)
}

fn valid_partial(action: &Value) -> bool {
    let fields = action.as_object().unwrap();
    if let Some(reuse) = action.get("reuse_tool_result") {
        let mut targets = BTreeSet::new();
        if !reuse.as_array().is_some_and(|mappings| {
            !mappings.is_empty() && mappings.iter().all(|mapping| {
                nonblank(&mapping["source_action_id"])
                    && mapping["target_action_id"].as_str().is_some_and(|id| !id.trim().is_empty() && targets.insert(id))
                    && mapping.as_object().is_some_and(|fields| match fields.len() {
                        2 => true,
                        4 => mapping["arguments"].is_object()
                            && matches!(mapping["output_position"].as_str(), Some("before" | "after")),
                        _ => false,
                    })
            })
        }) {
            return false;
        }
    }
    if !fields.keys().all(|key| ["intent", "results", "reuse_tool_result"].contains(&key.as_str())) {
        return false;
    }
    if let Some(results) = action["results"].as_array() {
        return (results.is_empty() && (action["intent"] == "Yield" || action.get("reuse_tool_result").is_some())
            || results.iter().map(|result| {
                serde_json::from_value(serde_json::json!({"id":result["id"], "files":result.get("files").cloned().unwrap_or_else(|| serde_json::json!([]))}))
            }).collect::<Result<Vec<_>, _>>().is_ok_and(|results|
                crate::protocol::contract::PartSelection::valid_results(&results)))
            && results.iter().all(|result| {
                result.as_object().is_some_and(|fields| fields.keys().all(|key| ["id", "files", "notification"].contains(&key.as_str())))
                    && nonblank(&result["notification"])
            });
    }
    action.get("results").is_none() && action.get("reuse_tool_result").is_some()
}

pub(super) fn ids(value: &Value, key: &str) -> io::Result<BTreeSet<String>> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid("Decision view must be an array"))?;
    let mut ids = BTreeSet::new();
    for item in items {
        let id = item[key]
            .as_str()
            .ok_or_else(|| invalid(format!("view missing {key}")))?;
        require(ids.insert(id.to_owned()), "duplicate ID in input view")?;
    }
    Ok(ids)
}

