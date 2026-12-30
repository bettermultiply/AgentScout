use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Component, Path};

use serde_json::Value;
use yaml_rust2::parser::{Event, EventReceiver, Parser};
use yaml_rust2::scanner::TScalarStyle;

use super::compile::{ActionIoScope, Binding, CANDIDATE_FIELDS, EffectBinding, ExtentBinding, MatchBinding, PredictBinding, SelectBinding};
use crate::control_plane::gateway::agent::protocol::ActionKind;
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

pub(super) fn parse_yaml_value(text: &str) -> io::Result<Value> {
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
    Ok(receiver.root.unwrap_or(Value::Null))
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
        (!grant.models.is_empty() || !grant.embed_models.is_empty()) && grant.models.iter().all(|id| model_id(id)),
        "policy_model_grant models must use provider/model format",
    )?;
    require(
        grant.embed_models.iter().all(|id| model_id(id)),
        "policy_model_grant embed_models must use provider/model format",
    )?;
    require((1..=16).contains(&grant.max_requests), "invalid policy_model_grant max_requests")?;
    require((100..=300_000).contains(&grant.timeout_ms), "invalid policy_model_grant timeout_ms")?;
    require(grant.max_prompt_bytes.is_none_or(|bytes| (1024..=2_097_152).contains(&bytes)), "invalid policy_model_grant max_prompt_bytes")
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
    let uses_action_io = binding.inputs.iter().any(|input| {
        matches!(
            ContextField::parse_input(input),
            Some(ContextField::ActionReads | ContextField::ActionWrites)
        )
    });
    require(
        !uses_action_io || binding.action_io_scope.is_some(),
        "action_reads/action_writes require explicit action_io_scope: since_chance | full",
    )?;
    require(
        !(matches!(decision, Decision::Select | Decision::Rebalance)
            && binding.action_io_scope == Some(ActionIoScope::SinceChance)),
        "select/rebalance has no associated Chance; action_io_scope must be full",
    )?;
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
        map.keys().all(|k| {
            required.contains(&k.as_str())
                || (decision == Decision::Dispose && k == "deferred_fork_post_writes")
        }),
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
        let per_candidate = decision == Decision::Dispose && field.is_per_branch_in_dispose();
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
                && inputs.iter().any(|i| i == field.input_path()));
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
                | ContextField::ActionWrites
                | ContextField::ActionReads
                | ContextField::ActionNetAccesses
                | ContextField::ToolLatency
                | ContextField::InferenceLoad
                | ContextField::UserTask
                | ContextField::PolicyState
                | ContextField::AuthoritySuffix
                | ContextField::ActionFreshness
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
                data["parent_branch_id"].as_str().is_some_and(|s| !s.is_empty()),
                "dispose parent_branch_id must be a non-empty string",
            )?;
            let candidates = data["candidates"]
                .as_array()
                .ok_or_else(|| invalid("dispose candidates must be an array"))?;
            require(!candidates.is_empty(), "dispose candidates must be non-empty")?;
            let mut seen = BTreeSet::new();
            let mut has_local: Option<bool> = None;
            for entry in candidates {
                let id = entry["branch_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| invalid("dispose candidate missing branch_id"))?;
                require(seen.insert(id), "duplicate dispose candidate branch_id")?;
                require(
                    entry.get("resolution").is_none(),
                    "dispose candidate must not contain legacy resolution field",
                )?;
                require(
                    entry["chance_id"].as_str().is_some_and(|s| !s.is_empty()),
                    "dispose candidate missing chance_id",
                )?;
                require(
                    entry.get("match").is_some_and(Value::is_object),
                    "dispose candidate missing non-null match result",
                )?;
                require(
                    entry.get("is_finished").is_some_and(Value::is_boolean),
                    "dispose candidate missing is_finished boolean",
                )?;
                require(
                    entry.get("yielded").is_some_and(Value::is_boolean),
                    "dispose candidate missing yielded boolean",
                )?;
                let entry_has_local = entry.get("local_disposition").is_some_and(|v| !v.is_null());
                if let Some(expected) = has_local {
                    require(
                        expected == entry_has_local,
                        "dispose candidates must uniformly include or omit local_disposition",
                    )?;
                } else {
                    has_local = Some(entry_has_local);
                }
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
            "parent_branch_id",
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
    super::contract::validate_decision_result(decision, data, result)
}

pub(super) fn valid_proposal(value: &Value, nullable: bool) -> bool {
    super::contract::validate_proposal_value(value, nullable)
}

pub(super) fn valid_candidate_fields(value: &Value, nullable: bool) -> bool {
    super::contract::validate_candidate_fields_value(value, nullable)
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
