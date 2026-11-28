
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Component, Path};

use serde_json::Value;
use yaml_rust2::scanner::{Scanner, TokenType};

use super::compile::{Binding, CANDIDATE_FIELDS};
use super::decision::Decision;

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

pub(super) fn check_yaml(text: &str) -> io::Result<()> {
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
    walk(&value)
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
    if binding.launch_mode.is_some() {
        require(decision == Decision::Launch, "launch_mode is only supported by launch")?;
        return require(*binding == Binding { launch_mode: binding.launch_mode, ..Binding::default() },
            "built-in launch does not accept a function, inputs or policy_config");
    }
    require(decision == Decision::Select || (binding.max_active_candidates.is_none() && binding.order.is_none()),
        "max_active_candidates and order are only supported by select")?;
    require(!binding.independent || decision == Decision::Launch,
        "independent is only supported by launch")?;
    require(binding.history.as_ref().is_none_or(|history| {
        decision == Decision::Predict && history.mode == "transcript_tail"
            && (1..=64).contains(&history.max_entries) && binding.inputs.iter().any(|input| input == "history")
    }), "invalid history projection")?;
    require(binding.outcome.as_ref().is_none_or(|outcome| {
        decision == Decision::Match && outcome == "tool_output" && binding.inputs.iter().any(|input| input == "outcome")
    }), "invalid outcome projection")?;
    if let Some(draft) = &binding.draft {
        require(decision == Decision::Predict && *binding == Binding {
            draft: Some(draft.clone()), ..Binding::default()
        }, "predict.draft cannot be combined with a function, inputs or other configuration")?;
        check_json(draft, 0)?;
        return require(draft.get("payload").is_none() && valid_proposal(draft, false), "invalid predict.draft");
    }
    require(binding.defaults.is_empty() || (decision == Decision::Predict && binding.has_function()
        && binding.defaults.keys().all(|key| CANDIDATE_FIELDS.contains(&key.as_str()))
        && valid_candidate_fields(&serde_json::to_value(&binding.defaults)?, false)), "invalid predict.defaults")?;
    if decision == Decision::Dispose && !binding.has_function() {
        return require(*binding == Binding::default(), "built-in dispose does not accept inputs or policy_config");
    }
    require(binding.max_steps.is_none_or(|steps| decision == Decision::Extent && (1..=(1u64 << 53) - 1).contains(&steps)),
        "extent.max_steps must be a positive safe integer")?;
    require(binding.stop_at.is_none_or(|phase| decision == Decision::Extent && matches!(phase,
        crate::control_plane::gateway::agent::protocol::ActionKind::ModelInference |
        crate::control_plane::gateway::agent::protocol::ActionKind::ToolExecution)), "invalid extent.stop_at")?;
    if binding.disabled {
        return require(decision == Decision::Rebalance
            && *binding == Binding { disabled: true, ..Binding::default() },
            "disabled rebalance cannot declare a binding");
    }
    if let Some(exact) = binding.exact {
        return require(decision == Decision::Match
            && *binding == Binding { exact: Some(exact), ..Binding::default() },
            "exact match cannot declare a Python binding or inputs");
    }
    require(decision == Decision::Effect || (binding.tools.is_empty() && binding.default.is_none()),
        "tools and default only apply to effect")?;
    if decision == Decision::Effect {
        require(binding.tools.keys().all(|name| !name.trim().is_empty()), "invalid effect tool name")?;
        if !binding.has_function() {
            return require(binding.policy_config.is_empty() && binding.inputs.is_empty(),
                "declarative effect cannot declare Python inputs or policy_config");
        }
    }
    if decision == Decision::Extent && !binding.has_function() {
        return require((binding.max_steps.is_some() || binding.stop_at.is_some())
            && binding.policy_config.is_empty() && binding.inputs.is_empty(),
            "declarative extent requires max_steps or stop_at and does not accept policy_config or inputs");
    }
    if decision == Decision::Select {
        if binding.declarative_select() {
            require(binding.max_active_candidates.is_some(), "declarative select requires max_active_candidates")?;
            return require(binding.policy_config.is_empty() && binding.inputs.is_empty(),
                "declarative select does not accept policy_config or inputs");
        }
        require(binding.order.is_none(), "order only applies to declarative select")?;
    }
    require(
        files.contains_key(&binding.file) && binding.file.ends_with(".py"),
        "entry file must be a declared Python file",
    )?;
    require(
        identifier(&binding.function),
        "function must be a top-level identifier",
    )?;
    let (_, optional) = decision.fields();
    let mut seen = BTreeSet::new();
    for input in &binding.inputs {
        require(
            (optional.contains(&input.as_str())
                || (decision == Decision::Extent
                    && [
                        "process_state.hook_count",
                        "process_state.active_time",
                        "process_state.resource_counters",
                        "process_state.result_facts",
                        "process_state.semantic_facts",
                    ]
                    .contains(&input.as_str())))
                && seen.insert(input),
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

pub(super) fn validate_fidelity(fidelity: &str, has_absent: bool) -> io::Result<()> {
    require(!has_absent || fidelity != "Trajectory-equivalent",
        "launch: absent is incompatible with Trajectory-equivalent fidelity")?;
    require(fidelity == "Best-effort", "only Best-effort is supported; stronger guarantees are not implemented")
}

pub(super) fn validate_data(decision: Decision, binding: &Binding, data: &Value) -> io::Result<()> {
    check_json(data, 0)?;
    let map = data
        .as_object()
        .ok_or_else(|| invalid("Decision data must be an object"))?;
    let (required, _) = decision.fields();
    require(
        required.iter().all(|k| map.contains_key(*k))
            && binding.inputs.iter().all(|k| {
                let mut value = data;
                for part in k.split('.') {
                    if let Some(next) = value.get(part) {
                        value = next;
                    } else {
                        return false;
                    }
                }
                true
            }),
        "missing Decision input",
    )?;
    require(
        map.keys()
            .all(|k| required.contains(&k.as_str()) || binding.inputs.contains(k)
                || (k == "policy_state" && map[k].is_object())),
        "input is outside this Decision's declared data",
    )?;
    if decision == Decision::Extent {
        let state = data["process_state"]
            .as_object()
            .ok_or_else(|| invalid("process_state must be an object"))?;
        require(
            state.keys().all(|k| {
                ["steps_completed", "phase"].contains(&k.as_str())
                    || binding.inputs.contains(&format!("process_state.{k}"))
            }),
            "undeclared process_state metric",
        )?;
        require(
            data["process_state"]["steps_completed"]
                .as_i64()
                .is_some_and(|v| v >= 0)
                && data["process_state"]["phase"].is_string(),
            "invalid process progress",
        )?;
        if let Some(value) = state.get("active_time") {
            require(
                value.as_f64().is_some_and(|n| n >= 0.0),
                "active_time must be nonnegative seconds",
            )?;
        }
        for key in ["resource_counters", "result_facts", "semantic_facts"] {
            if let Some(value) = state.get(key) {
                require(value.is_object(), "optional process facts must be objects")?;
            }
        }
    }
    match decision {
        Decision::AdmitCheck => require(data["op"]["kind"].is_string(), "op must contain kind")?,
        Decision::Select => {
            ids(&data["frontier_view"], "chance_id")?;
            if binding.max_active_candidates.is_some() {
                require(nonnegative_usize(&data["scheduling_context"]["active_candidate_count"]).is_some(),
                    "select requires a nonnegative active_candidate_count")?;
            }
            if binding.declarative_select() {
                require(data["frontier_view"].as_array().unwrap().iter()
                    .all(|chance| nonnegative_usize(&chance["assumption_depth"]).is_some()),
                    "declarative select requires a nonnegative assumption_depth")?;
            }
        }
        Decision::Rebalance => {
            let active = ids(&data["active_view"], "branch_id")?;
            let paused = ids(&data["paused_view"], "branch_id")?;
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
            data["candidate_view"].is_array(),
            "candidate_view must be an array",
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
    for key in required.iter().copied().chain(
        binding
            .inputs
            .iter()
            .map(String::as_str)
            .filter(|k| !k.contains('.')),
    ) {
        if ![
            "frontier_view",
            "active_view",
            "paused_view",
            "candidate_view",
            "assumption_set",
            "resolution",
            "history",
            "outcome",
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

pub(super) fn validate_evaluation(decision: Decision, data: &Value, output: &Value) -> io::Result<()> {
    check_json(output, 0)?;
    if let Some(patch) = output.get("policy_state_patch") {
        require(data.get("policy_state").is_some_and(Value::is_object), "Decision has no Policy state")?;
        require(patch.as_object().is_some_and(|patch| !patch.contains_key("delivered_results")),
            "policy_state_patch must be an object and cannot update delivered_results")?;
        require(output.as_object().is_some_and(|fields| fields.len() == 2), "invalid Policy result envelope")?;
        let result = output.get("result").ok_or_else(|| invalid("missing Policy result"))?;
        validate_result(decision, data, result)
    } else {
        validate_result(decision, data, output)
    }
}

pub(super) fn validate_result(decision: Decision, data: &Value, result: &Value) -> io::Result<()> {
    check_json(result, 0)?;
    let valid = match decision {
        Decision::AdmitCheck | Decision::Launch => {
            result.is_boolean()
        }
        Decision::Extent => result
            .as_str()
            .is_some_and(|v| ["stop", "continue"].contains(&v)),
        Decision::Select => {
            let candidates = ids(&data["frontier_view"], "chance_id")?;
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
            let mut candidates = ids(&data["active_view"], "branch_id")?;
            candidates.extend(ids(&data["paused_view"], "branch_id")?);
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
            result.as_object().is_some_and(|m| m.keys().all(|k| ["mode", "reason"].contains(&k.as_str())))
                && result.get("reason").is_none_or(Value::is_string)
                && result["mode"].as_str().is_some_and(|s| {
                    ["block", "deny", "allow", "default", "stage", "simulate"].contains(&s)
                })
        }
        Decision::Match => {
            let facts_valid = data["match_context"].as_object().is_some_and(|context| {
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
                        Some("Yield") => resolution != "accepted" && actions.len() == 1
                            && first.as_object().is_some_and(|fields| fields.len() == 2)
                            && first["results"].as_array().is_some_and(|results| {
                                results.iter().all(|result| result["files"] == serde_json::json!([]))
                                    && (results.is_empty() || valid_partial(first))
                            }),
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

#[cfg(test)]
#[test]
fn yield_is_a_notification_only_nonterminal_disposition() {
    use serde_json::json;
    let good = json!({"intent":"Yield", "results":[{"id":"tool-1", "files":[], "notification":"test result"}]});
    let validate = |resolution: &str, actions: Value| {
        validate_result(Decision::Dispose, &json!({"resolution":resolution}), &json!({"actions":actions}))
    };
    for resolution in ["rejected", "indeterminate", "extent_reached"] {
        assert!(validate(resolution, json!([good])).is_ok());
    }
    assert!(validate("rejected", json!([{"intent":"Yield", "results":[]}])).is_ok());
    assert!(validate("accepted", json!([good])).is_err());
    assert!(validate("rejected", json!([good, {"intent":"Discard"}])).is_err());
    for result in [json!({"id":"t", "notification":"x"}),
        json!({"id":"t", "files":["file"], "notification":"x"}),
        json!({"id":"t", "files":[], "notification":" "})] {
        assert!(validate("rejected", json!([{"intent":"Yield", "results":[result]}])).is_err());
    }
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
    let mut seen = BTreeSet::new();
    if let Some(reuse) = action.get("reuse_tool_result") {
        let mut targets = BTreeSet::new();
        if action["intent"] != "Salvage" || !reuse.as_array().is_some_and(|mappings| {
            !mappings.is_empty() && mappings.iter().all(|mapping| {
                nonblank(&mapping["source_action_id"])
                    && mapping["target_action_id"].as_str().is_some_and(|id| !id.trim().is_empty() && targets.insert(id))
                    && mapping.as_object().is_some_and(|fields| match fields.len() {
                        2 => true,
                        4 => mapping["arguments"].is_object()
                            && matches!(mapping["output_position"].as_str(), Some("before" | "after")),
                        _ => false,
                    })
                    && action["results"].as_array().is_none_or(|results| {
                        results.iter().any(|result| result["id"] == mapping["source_action_id"])
                    })
            })
        }) {
            return false;
        }
    }
    if let Some(results) = action["results"].as_array() {
        return fields.keys().all(|key| ["intent", "results", "reuse_tool_result"].contains(&key.as_str()))
            && crate::protocol::contract::PartSelection::valid_results(&results.iter().map(|result| {
                serde_json::from_value(serde_json::json!({"id":result["id"], "files":result.get("files").cloned().unwrap_or_else(|| serde_json::json!([]))}))
            }).collect::<Result<Vec<_>, _>>().unwrap_or_default())
            && results.iter().all(|result| {
                result.as_object().is_some_and(|fields| fields.keys().all(|key| ["id", "files", "notification"].contains(&key.as_str())))
                    && nonblank(&result["notification"])
            });
    }
    fields.keys().all(|key| ["intent", "scopes", "notification", "reuse_tool_result"].contains(&key.as_str()))
        && action["scopes"].as_array().is_some_and(|scopes| {
            !scopes.is_empty()
                && (action.get("reuse_tool_result").is_none() && scopes.iter().all(|scope| scope.as_str().is_some_and(|p| p.starts_with('/')))
                    || scopes.iter().all(|scope| scope == "workspace" || scope == "tmp"))
                && scopes.iter().all(|scope| {
                scope.as_str().is_some_and(|path| {
                    (matches!(path, "workspace" | "tmp") || crate::protocol::contract::PartSelection::valid_results(&[
                        crate::protocol::contract::PartResult { id: "scope".into(), files: vec![path.into()] }
                    ])) && seen.insert(path)
                })
            })
        })
        && action.get("notification").is_none_or(nonblank)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_proposals_validate_candidate_model_options() {
        let mut prediction = json!({"generation":"batch", "proposals":[{
            "payload": "predicted output", "model":"fixture/candidate", "thinking":"low", "candidate_guidance":"focus"
        }]});
        assert!(validate_result(Decision::Predict, &Value::Null, &prediction).is_ok());
        for (field, invalid) in [("model", json!(3)), ("thinking", json!("maximum")), ("candidate_guidance", json!(" "))] {
            let options = prediction["proposals"][0].as_object_mut().unwrap();
            let original = options.insert(field.into(), invalid).unwrap();
            assert!(validate_result(Decision::Predict, &Value::Null, &prediction).is_err());
            prediction["proposals"][0][field] = original;
        }
    }

    #[test]
    fn salvage_acceptance_and_recovery_use_the_same_intent() {
        let salvage = json!({"intent":"Salvage", "scopes":["workspace"]});
        let valid = |resolution, actions| validate_result(Decision::Dispose, &json!({"resolution":resolution}), &json!({"actions":actions})).is_ok();
        assert!(valid("accepted", json!([salvage])));
        for resolution in ["rejected", "preempted", "extent_reached"] {
            assert!(valid(resolution, json!([salvage, {"intent":"Discard"}])));
            assert!(!valid(resolution, json!([salvage])));
        }
        let notification_only = json!({"intent":"Salvage", "results":[{"id":"test", "files":[], "notification":"test outcome"}]});
        assert!(valid("accepted", json!([notification_only])));
        assert!(valid("rejected", json!([notification_only, {"intent":"Discard"}])));
        assert!(!valid("accepted", json!([{"intent":"Reuse", "scopes":["workspace"]}])));
    }

    #[test]
    fn proposal_fields_are_validated_together() {
        let valid = |proposal| validate_result(Decision::Predict, &Value::Null,
            &json!({"generation":"batch", "proposals":[proposal]})).is_ok();
        assert!(valid(json!({"model":"fixture/candidate"})));
        assert!(valid(json!({"model":"fixture/candidate", "allow_promote":false, "environment_base":"initial",
            "provenance":{"source":"rule", "label":"baseline", "confidence":1, "extra":{"phase":"verification"}}})));
        for fields in [
            json!({"max_candidate_model_steps": 1}), json!({"allow_promote":0}), json!({"environment_base":"initial"}),
            json!({"environment_base":"initial", "allow_promote":true}), json!({"environment_base":"unknown"}),
            json!({"provenance":null}), json!({"provenance":{"kind":"old"}}), json!({"provenance":{"source":" "}}),
            json!({"provenance":{"label":false}}), json!({"provenance":{"confidence":1.1}}),
            json!({"provenance":{"confidence":"0.5"}}), json!({"provenance":{"extra":[]}}),
        ] {
            let mut proposal = fields;
            proposal["model"] = json!("fixture/candidate");
            assert!(!valid(proposal.clone()), "{proposal}");
        }
    }
}
