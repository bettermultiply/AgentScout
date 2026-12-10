
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Component, Path};

use serde_json::Value;
use yaml_rust2::parser::{Event, EventReceiver, Parser};
use yaml_rust2::scanner::TScalarStyle;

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

enum YamlContainer {
    Seq(Vec<Value>),
    Map {
        entries: serde_json::Map<String, Value>,
        pending_key: Option<String>,
    },
}

struct YamlToJson {
    stack: Vec<YamlContainer>,
    root: Option<Value>,
    docs: usize,
    error: Option<io::Error>,
}

impl YamlToJson {
    fn new() -> Self {
        Self {
            stack: Vec::new(),
            root: None,
            docs: 0,
            error: None,
        }
    }

    fn fail(&mut self, message: impl std::fmt::Display) {
        if self.error.is_none() {
            self.error = Some(invalid(message));
        }
    }

    fn expecting_map_key(&self) -> bool {
        matches!(
            self.stack.last(),
            Some(YamlContainer::Map {
                pending_key: None,
                ..
            })
        )
    }

    fn push_value(&mut self, value: Value) {
        match self.stack.last_mut() {
            Some(YamlContainer::Seq(items)) => items.push(value),
            Some(YamlContainer::Map {
                entries,
                pending_key,
            }) => {
                if let Some(key) = pending_key.take() {
                    entries.insert(key, value);
                } else {
                    self.fail("YAML keys must be strings; merge keys are forbidden");
                }
            }
            None => self.root = Some(value),
        }
    }
}

fn parse_plain_yaml_scalar(text: &str) -> io::Result<Value> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        ".nan" | ".NaN" | ".NAN" | ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF"
        | "-.inf" | "-.Inf" | "-.INF" => return Err(invalid("invalid YAML number")),
        _ => {}
    }
    if let Some(hex) = text.strip_prefix("0x")
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return i64::from_str_radix(hex, 16)
            .map(|n| Value::Number(n.into()))
            .map_err(|_| invalid("invalid YAML number"));
    }
    if let Some(oct) = text.strip_prefix("0o")
        && !oct.is_empty()
        && oct.bytes().all(|b| matches!(b, b'0'..=b'7'))
    {
        return i64::from_str_radix(oct, 8)
            .map(|n| Value::Number(n.into()))
            .map_err(|_| invalid("invalid YAML number"));
    }
    let unsigned = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    if !unsigned.is_empty() && unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return text
            .parse::<i64>()
            .map(|n| Value::Number(n.into()))
            .map_err(|_| invalid("invalid YAML number"));
    }
    if is_yaml_float(unsigned) {
        let parsed = text
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .and_then(serde_json::Number::from_f64)
            .ok_or_else(|| invalid("invalid YAML number"))?;
        return Ok(Value::Number(parsed));
    }
    Ok(Value::String(text.to_owned()))
}

fn is_yaml_float(unsigned: &str) -> bool {
    let (mantissa, exp) = match unsigned.find(['e', 'E']) {
        Some(idx) => (&unsigned[..idx], Some(&unsigned[idx + 1..])),
        None => (unsigned, None),
    };
    if let Some(exp) = exp {
        let exp = exp
            .strip_prefix('+')
            .or_else(|| exp.strip_prefix('-'))
            .unwrap_or(exp);
        if exp.is_empty() || !exp.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    if let Some((int_part, frac_part)) = mantissa.split_once('.') {
        (!int_part.is_empty() || !frac_part.is_empty())
            && int_part.bytes().all(|b| b.is_ascii_digit())
            && frac_part.bytes().all(|b| b.is_ascii_digit())
    } else {
        exp.is_some() && !mantissa.is_empty() && mantissa.bytes().all(|b| b.is_ascii_digit())
    }
}

impl EventReceiver for YamlToJson {
    fn on_event(&mut self, event: Event) {
        if self.error.is_some() {
            return;
        }
        match event {
            Event::StreamStart | Event::StreamEnd | Event::DocumentEnd | Event::Nothing => {}
            Event::DocumentStart => {
                self.docs += 1;
                if self.docs > 1 {
                    self.fail("multi-document YAML is not supported");
                }
            }
            Event::Alias(_) => {
                self.fail("YAML anchors, aliases, tags and directives are not supported");
            }
            Event::SequenceStart(aid, tag) => {
                if aid != 0 || tag.is_some() {
                    self.fail("YAML anchors, aliases, tags and directives are not supported");
                } else if self.expecting_map_key() {
                    self.fail("YAML keys must be strings; merge keys are forbidden");
                } else if self.stack.len() >= 32 {
                    self.fail("YAML nesting exceeds 32");
                } else {
                    self.stack.push(YamlContainer::Seq(Vec::new()));
                }
            }
            Event::MappingStart(aid, tag) => {
                if aid != 0 || tag.is_some() {
                    self.fail("YAML anchors, aliases, tags and directives are not supported");
                } else if self.expecting_map_key() {
                    self.fail("YAML keys must be strings; merge keys are forbidden");
                } else if self.stack.len() >= 32 {
                    self.fail("YAML nesting exceeds 32");
                } else {
                    self.stack.push(YamlContainer::Map {
                        entries: serde_json::Map::new(),
                        pending_key: None,
                    });
                }
            }
            Event::SequenceEnd => match self.stack.pop() {
                Some(YamlContainer::Seq(items)) => self.push_value(Value::Array(items)),
                _ => self.fail("unexpected YAML sequence end"),
            },
            Event::MappingEnd => match self.stack.pop() {
                Some(YamlContainer::Map {
                    entries,
                    pending_key: None,
                }) => self.push_value(Value::Object(entries)),
                _ => self.fail("unexpected YAML mapping end"),
            },
            Event::Scalar(text, style, aid, tag) => {
                if aid != 0 || tag.is_some() {
                    self.fail("YAML anchors, aliases, tags and directives are not supported");
                    return;
                }
                if self.expecting_map_key() {
                    if text == "<<" {
                        self.fail("YAML keys must be strings; merge keys are forbidden");
                        return;
                    }
                    if style == TScalarStyle::Plain {
                        match parse_plain_yaml_scalar(&text) {
                            Ok(Value::String(_)) => {}
                            _ => {
                                self.fail("YAML keys must be strings; merge keys are forbidden");
                                return;
                            }
                        }
                    }
                    if let Some(YamlContainer::Map {
                        entries,
                        pending_key,
                    }) = self.stack.last_mut()
                    {
                        if entries.contains_key(&text) {
                            self.fail(format!("duplicate YAML key: {text}"));
                            return;
                        }
                        *pending_key = Some(text);
                    }
                    return;
                }
                let value = if style == TScalarStyle::Plain {
                    match parse_plain_yaml_scalar(&text) {
                        Ok(v) => v,
                        Err(err) => {
                            self.error = Some(err);
                            return;
                        }
                    }
                } else {
                    Value::String(text)
                };
                self.push_value(value);
            }
        }
    }
}

pub(super) fn parse_yaml<T: serde::de::DeserializeOwned>(text: &str) -> io::Result<T> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with('%') {
            return Err(invalid(
                "YAML anchors, aliases, tags and directives are not supported",
            ));
        }
        break;
    }
    let mut receiver = YamlToJson::new();
    Parser::new_from_str(text)
        .load(&mut receiver, true)
        .map_err(invalid)?;
    if let Some(err) = receiver.error {
        return Err(err);
    }
    let value = receiver.root.unwrap_or(Value::Null);
    serde_json::from_value(value).map_err(invalid)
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

    // Every declared optional input must be present under context (or per candidate for Dispose).
    for input in inputs {
        let Some(field) = ContextField::parse_input(input) else {
            return Err(invalid("invalid declared optional input"));
        };
        let per_candidate = decision == Decision::Dispose
            && matches!(
                field,
                ContextField::CandidateResults
                    | ContextField::ActionWrites
                    | ContextField::ActionReads
                    | ContextField::UnchangedOverlaps
            );
        if per_candidate {
            let present = data["candidates"].as_array().is_some_and(|list| {
                list.iter().all(|entry| entry.get(field.as_str()).is_some())
            });
            require(present, "missing Decision input")?;
        } else {
            require(ctx.contains_key(field.as_str()), "missing Decision input")?;
        }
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
        Decision::Dispose => {
            require(
                data["chance_id"].as_str().is_some_and(|s| !s.is_empty()),
                "dispose chance_id must be a non-empty string",
            )?;
            let candidates = data["candidates"]
                .as_array()
                .ok_or_else(|| invalid("dispose candidates must be an array"))?;
            require(!candidates.is_empty(), "dispose candidates must be non-empty")?;
            let mut seen = BTreeSet::new();
            for entry in candidates {
                let id = entry["branch_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| invalid("dispose candidate missing branch_id"))?;
                require(seen.insert(id), "duplicate dispose candidate branch_id")?;
                require(
                    entry["resolution"].as_str().is_some_and(|r| {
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
                )?;
            }
        }
        _ => {}
    }
    for &key in required {
        if ![
            "pending_chances",
            "active",
            "paused",
            "candidates",
            "assumption_set",
            "chance_id",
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
        Decision::AdmitCheck => {
            result.is_boolean()
                || result.as_object().is_some_and(|fields| {
                    let Some(admitted) = fields.get("admit").and_then(Value::as_bool) else {
                        return false;
                    };
                    let recheck = fields.get("recheck_after_ms").filter(|v| !v.is_null());
                    let split = fields.get("split").filter(|v| !v.is_null());
                    let recheck_ok = recheck
                        .is_none_or(|v| !admitted && split.is_none() && v.as_u64().is_some());
                    let split_ok = split.is_none_or(|v| {
                        !admitted
                            && v.as_object().is_some_and(|s| {
                                s.len() == 1
                                    && s.get("segments").and_then(Value::as_array).is_some_and(
                                        |segments| {
                                            segments.len() >= 2
                                                && segments.iter().enumerate().all(|(idx, seg)| {
                                                    seg.as_object().is_some_and(|obj| {
                                                        let cmd_ok = obj
                                                            .get("command")
                                                            .and_then(Value::as_str)
                                                            .is_some_and(|c| !c.trim().is_empty());
                                                        let op_val = obj.get("op");
                                                        let op_ok = if idx == 0 {
                                                            op_val.is_none_or(Value::is_null)
                                                        } else {
                                                            op_val.and_then(Value::as_str).is_some_and(
                                                                |op| matches!(op, "&&" | "||" | ";" | "\n"),
                                                            )
                                                        };
                                                        let expected_len = 1
                                                            + usize::from(obj.contains_key("op"));
                                                        cmd_ok && op_ok && obj.len() == expected_len
                                                    })
                                                })
                                        },
                                    )
                            })
                    });
                    let allowed_len = 1
                        + usize::from(fields.contains_key("recheck_after_ms"))
                        + usize::from(fields.contains_key("split"));
                    recheck_ok && split_ok && fields.len() == allowed_len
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
                    .is_some_and(|m| m.keys().all(|k| ["verdict", "details"].contains(&k.as_str())))
                && result["verdict"].as_str().is_some_and(|v| {
                    ["compatible", "incompatible", "indeterminate", "error"].contains(&v)
                })
                && result.get("details").is_none_or(Value::is_object)
        }
        Decision::Dispose => valid_cohort_dispose(data, result),
    };
    require(
        valid,
        &format!(
            "invalid or currently unsupported {} result",
            decision.as_str()
        ),
    )
}
fn notification_only_partial(action: &Value) -> bool {
    action.get("reuse_tool_result").is_none()
        && action.get("model_output").is_none()
        && action.get("results").and_then(Value::as_array).is_some_and(|results| {
            results.iter().all(|item| {
                item.get("files")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            })
        })
}

fn valid_cohort_dispose(data: &Value, result: &Value) -> bool {
    let Some(candidates) = data["candidates"].as_array() else {
        return false;
    };
    let Some(root) = result.as_object() else {
        return false;
    };
    if root.len() != 1 {
        return false;
    }
    let Some(dispositions) = root.get("dispositions").and_then(Value::as_object) else {
        return false;
    };
    if dispositions.len() != candidates.len() {
        return false;
    }
    let discard = json_discard();
    let mut winners = 0usize;
    let mut has_promote = false;
    for entry in candidates {
        let Some(branch_id) = entry["branch_id"].as_str() else {
            return false;
        };
        let Some(disp) = dispositions.get(branch_id).and_then(Value::as_object) else {
            return false;
        };
        if disp.len() != 1 {
            return false;
        }
        let Some(actions) = disp.get("actions").and_then(Value::as_array) else {
            return false;
        };
        let resolution = &entry["resolution"];
        if actions.is_empty() {
            if !resolution.as_str().is_some_and(|r| ["indeterminate", "error", "extent_reached"].contains(&r)) {
                return false;
            }
            continue;
        }
        let first = &actions[0];
        let ok = match first["intent"].as_str() {
            Some("Promote") => {
                winners += 1;
                has_promote = true;
                resolution == "accepted"
                    && actions.len() == 1
                    && first.as_object().unwrap().keys().all(|k| ["intent", "notification"].contains(&k.as_str()))
                    && first.get("notification").is_none_or(nonblank)
            }
            Some("Salvage") => {
                let winner = resolution == "accepted" && actions.len() == 1;
                if winner {
                    winners += 1;
                }
                valid_partial(first) && (winner || actions.get(1..) == Some(std::slice::from_ref(&discard)))
            }
            Some("Yield") => actions.len() == 1 && valid_partial(first),
            Some("Discard") => actions == std::slice::from_ref(&discard),
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    if winners > 1 {
        return false;
    }
    if has_promote {
        for entry in candidates {
            let branch_id = entry["branch_id"].as_str().unwrap();
            let actions = dispositions[branch_id]["actions"].as_array().unwrap();
            let Some(first) = actions.first() else {
                return false;
            };
            match first["intent"].as_str() {
                Some("Promote") | Some("Discard") => {}
                Some("Salvage") => {
                    if actions.get(1..) != Some(std::slice::from_ref(&discard)) || !notification_only_partial(first) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }
    true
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
    if let Some(model_output) = action.get("model_output")
        && (action["intent"] != "Salvage"
            || action.get("reuse_tool_result").is_some()
            || !valid_model_output(model_output))
    {
        return false;
    }
    if !fields.keys().all(|key| ["intent", "results", "reuse_tool_result", "model_output"].contains(&key.as_str())) {
        return false;
    }
    let has_handoff = action.get("reuse_tool_result").is_some() || action.get("model_output").is_some();
    if let Some(results) = action["results"].as_array() {
        return (results.is_empty() && (action["intent"] == "Yield" || has_handoff)
            || results.iter().map(|result| {
                serde_json::from_value(serde_json::json!({"id":result["id"], "files":result.get("files").cloned().unwrap_or_else(|| serde_json::json!([]))}))
            }).collect::<Result<Vec<_>, _>>().is_ok_and(|results|
                crate::protocol::contract::PartSelection::valid_results(&results)))
            && results.iter().all(|result| {
                result.as_object().is_some_and(|fields| fields.keys().all(|key| ["id", "files", "notification"].contains(&key.as_str())))
                    && nonblank(&result["notification"])
            });
    }
    action.get("results").is_none() && has_handoff
}

fn valid_model_output(value: &Value) -> bool {
    let Some(fields) = value.as_object() else { return false };
    match value["kind"].as_str() {
        Some("tool_calls") => {
            fields.len() == 2
                && value["tool_calls"].as_array().is_some_and(|calls| {
                    !calls.is_empty()
                        && calls.iter().all(|call| {
                            call.as_object().is_some_and(|fields| fields.len() == 2)
                                && nonblank(&call["name"])
                                && call["arguments"].is_object()
                        })
                })
        }
        Some("text") => fields.len() == 2 && nonblank(&value["text"]),
        _ => false,
    }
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
    use super::parse_yaml;
    use serde_json::{Value, json};

    #[test]
    fn parse_yaml_handles_core_scalars_and_nested_structures() {
        let yaml = r#"
version: 1
enabled: true
disabled: false
empty: null
tilde: ~
quoted_num: "123"
quoted_bool: "true"
neg: -42
hex: 0x10
oct: 0o10
ratio: 0.75
items:
  - alpha
  - nested: {k: "v"}
"#;
        let parsed: Value = parse_yaml(yaml).unwrap();
        assert_eq!(
            parsed,
            json!({
                "version": 1,
                "enabled": true,
                "disabled": false,
                "empty": null,
                "tilde": null,
                "quoted_num": "123",
                "quoted_bool": "true",
                "neg": -42,
                "hex": 16,
                "oct": 8,
                "ratio": 0.75,
                "items": ["alpha", {"nested": {"k": "v"}}],
            })
        );
    }

    #[test]
    fn parse_yaml_rejects_unsafe_and_invalid_constructs() {
        assert!(parse_yaml::<Value>("a: &x 1\nb: *x\n").is_err());
        assert!(parse_yaml::<Value>("a: !tag 1\n").is_err());
        assert!(parse_yaml::<Value>("%YAML 1.2\n---\na: 1\n").is_err());
        assert!(parse_yaml::<Value>("a: 1\na: 2\n").is_err());
        assert!(parse_yaml::<Value>("<<: {a: 1}\n").is_err());
        assert!(parse_yaml::<Value>("123: value\n").is_err());
        assert!(parse_yaml::<Value>("true: value\n").is_err());
        assert!(parse_yaml::<Value>("a: .inf\n").is_err());
        assert!(parse_yaml::<Value>("a: .nan\n").is_err());
        assert!(parse_yaml::<Value>("a: 18446744073709551615\n").is_err());
        assert!(parse_yaml::<Value>("a: 1\n---\nb: 2\n").is_err());
        let deep = format!("{}{}", "[".repeat(33), "]".repeat(33));
        assert!(parse_yaml::<Value>(&deep).is_err());
    }

    #[test]
    fn valid_partial_accepts_model_output_only_for_salvage_without_tool_reuse() {
        let tool_calls = json!({"kind": "tool_calls", "tool_calls": [{"name": "read", "arguments": {"path": "a.rs"}}]});
        let text = json!({"kind": "text", "text": "Done."});
        assert!(super::valid_partial(&json!({"intent": "Salvage", "results": [], "model_output": tool_calls})));
        assert!(super::valid_partial(&json!({"intent": "Salvage", "model_output": text})));
        assert!(super::valid_partial(&json!({
            "intent": "Salvage",
            "results": [{"id": "step-1", "files": [], "notification": "kept"}],
            "model_output": tool_calls
        })));
        assert!(!super::valid_partial(&json!({"intent": "Yield", "results": [], "model_output": text})));
        assert!(!super::valid_partial(&json!({
            "intent": "Salvage",
            "reuse_tool_result": [{"source_action_id": "s", "target_action_id": "t"}],
            "model_output": text
        })));
        assert!(!super::valid_partial(&json!({"intent": "Salvage", "model_output": {"kind": "tool_calls", "tool_calls": []}})));
        assert!(!super::valid_partial(&json!({"intent": "Salvage", "model_output": {"kind": "text", "text": "   "}})));
        assert!(!super::valid_partial(&json!({"intent": "Salvage", "model_output": {"kind": "text", "text": "ok", "extra": 1}})));
    }

    #[test]
    fn parse_yaml_accepts_all_builtin_policy_manifests() {
        for entry in std::fs::read_dir("assets/policy").unwrap() {
            let path = entry.unwrap().path().join("policy.yaml");
            let text = std::fs::read_to_string(&path).unwrap();
            let value: Value = parse_yaml(&text)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
            assert!(value.is_object(), "{} should be a mapping", path.display());
        }
    }

    #[test]
    fn cohort_dispose_enforces_single_winner_and_notification_only_sibling_salvage_with_promote() {
        use super::Decision;
        let match_data = json!({
            "proposal": {},
            "evidence": {},
            "context": {"operation_id": "op-1", "authority": {}, "candidate": {}}
        });
        assert!(super::validate_result(Decision::Match, &match_data, &json!({"verdict": "compatible", "details": {"ok": true}})).is_ok());
        assert!(super::validate_result(Decision::Match, &match_data, &json!({"verdict": "compatible", "score": 0.9})).is_err());

        let dispose_data = json!({
            "chance_id": "chance-1",
            "candidates": [
                {"branch_id": "c1", "resolution": "accepted"},
                {"branch_id": "c2", "resolution": "accepted"}
            ],
            "context": {}
        });
        // Reject two Promotes.
        assert!(super::validate_result(
            Decision::Dispose,
            &dispose_data,
            &json!({"dispositions": {
                "c1": {"actions": [{"intent": "Promote"}]},
                "c2": {"actions": [{"intent": "Promote"}]}
            }})
        ).is_err());
        // Reject file-bearing sibling Salvage alongside Promote.
        assert!(super::validate_result(
            Decision::Dispose,
            &dispose_data,
            &json!({"dispositions": {
                "c1": {"actions": [{"intent": "Promote"}]},
                "c2": {"actions": [
                    {"intent": "Salvage", "results": [{"id": "a1", "files": ["src/a.rs"], "notification": "edited"}]},
                    {"intent": "Discard"}
                ]}
            }})
        ).is_err());
        // Reject Yield alongside Promote.
        assert!(super::validate_result(
            Decision::Dispose,
            &dispose_data,
            &json!({"dispositions": {
                "c1": {"actions": [{"intent": "Promote"}]},
                "c2": {"actions": [{"intent": "Yield", "results": []}]}
            }})
        ).is_err());
        // Accept Promote + notification-only sibling Salvage + Discard.
        assert!(super::validate_result(
            Decision::Dispose,
            &dispose_data,
            &json!({"dispositions": {
                "c1": {"actions": [{"intent": "Promote"}]},
                "c2": {"actions": [
                    {"intent": "Salvage", "results": [{"id": "a1", "files": [], "notification": "extra finding"}]},
                    {"intent": "Discard"}
                ]}
            }})
        ).is_ok());
    }
}
