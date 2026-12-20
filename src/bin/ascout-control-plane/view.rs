use super::ui::{ObservedBranch, ObservedTree};
use ascout::control_plane::gateway::agent::protocol::{BlockedReason, BranchRole};
use ascout::control_plane::speculative_tree::{BranchStatus, CleanupState};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

pub fn short_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 16 {
        return id.to_string();
    }
    let head: String = chars[..8].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

pub fn role_label(role: BranchRole) -> &'static str {
    match role {
        BranchRole::Authority => "权威",
        BranchRole::Candidate => "候选",
    }
}

pub fn status_label(status: BranchStatus) -> &'static str {
    match status {
        BranchStatus::Running => "运行中",
        BranchStatus::Blocked(BlockedReason::ExtentReached) => "已阻塞：达到 extent",
        BranchStatus::Blocked(BlockedReason::Rebalanced) => "已阻塞：被 rebalance 暂停",
        BranchStatus::Blocked(BlockedReason::EffectWriteHeld) => "已暂停：写入结果等待全量晋升",
        BranchStatus::Blocked(BlockedReason::EffectGate) => "已阻塞：effect 未放行",
        BranchStatus::Finished => "已跑完，等待裁决",
        BranchStatus::Promoting => "正在晋级",
        BranchStatus::Promoted => "已晋级",
        BranchStatus::Discarded => "已丢弃",
    }
}

pub fn cleanup_label(state: CleanupState) -> &'static str {
    match state {
        CleanupState::NotNeeded => "",
        CleanupState::Pending => " · 清理待完成",
        CleanupState::Done => " · 已清理",
        CleanupState::Failed => " · 清理失败",
    }
}

/// Returns branches in hierarchical DFS order along with their tree prefix string.
pub fn ordered_tree_branches(tree: &ObservedTree) -> Vec<(&ObservedBranch, String)> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut roots: Vec<&str> = Vec::new();
    for (id, branch) in &tree.branches {
        match branch.parent_branch_id.as_deref() {
            Some(parent) if tree.branches.contains_key(parent) && parent != id.as_str() => {
                children.entry(parent).or_default().push(id.as_str());
            }
            _ => roots.push(id.as_str()),
        }
    }

    let mut out = Vec::with_capacity(tree.branches.len());
    let mut visited = HashSet::with_capacity(tree.branches.len());

    fn walk<'a>(
        id: &'a str,
        prefix: &str,
        connector: &str,
        child_prefix: &str,
        tree: &'a ObservedTree,
        children: &BTreeMap<&'a str, Vec<&'a str>>,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a ObservedBranch, String)>,
    ) {
        if !visited.insert(id) {
            return;
        }
        if let Some(branch) = tree.branches.get(id) {
            out.push((branch, format!("{prefix}{connector}")));
        }
        if let Some(kids) = children.get(id) {
            for (idx, &kid) in kids.iter().enumerate() {
                let is_last = idx + 1 == kids.len();
                let next_conn = if is_last { "└─ " } else { "├─ " };
                let next_child_prefix = if is_last {
                    format!("{child_prefix}   ")
                } else {
                    format!("{child_prefix}│  ")
                };
                walk(
                    kid,
                    child_prefix,
                    next_conn,
                    &next_child_prefix,
                    tree,
                    children,
                    visited,
                    out,
                );
            }
        }
    }

    for &root in &roots {
        walk(root, "", "", "", tree, &children, &mut visited, &mut out);
    }
    for (id, branch) in &tree.branches {
        if visited.insert(id.as_str()) {
            out.push((branch, String::new()));
        }
    }
    out
}

pub fn branch_details(branch: &ObservedBranch, tree: &ObservedTree, facts: &str) -> String {
    let note = match branch.status {
        BranchStatus::Discarded => "\n说明：已丢弃表示该候选没有被接受，不表示它一定不可行。\n",
        _ => "",
    };
    let current = if tree.authority_branch_id.as_ref() == Some(&branch.branch_id) {
        " · 当前主对话"
    } else {
        " · 非当前权威"
    };
    let cleanup = cleanup_label(branch.cleanup_state);
    let cleanup_reason = match (branch.cleanup_state, branch.cleanup_reason.as_deref()) {
        (CleanupState::Failed, Some(reason)) => format!("（{reason}）"),
        _ => String::new(),
    };
    format!(
        "Branch {} · 只读观察\n父分支：{}\n角色：{} · 状态：{}{cleanup}{cleanup_reason}{current}\n{note}观察不会改变主对话或接受候选。\n\n运行事实\n{}",
        branch.branch_id,
        branch.parent_branch_id.as_deref().unwrap_or("无（根分支）"),
        role_label(branch.role),
        status_label(branch.status),
        facts
    )
}

pub fn select_branch(tree: &ObservedTree, input: &str) -> Result<String, String> {
    let ordered = ordered_tree_branches(tree);
    input
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| ordered.get(n))
        .map(|(branch, _)| branch.branch_id.clone())
        .ok_or_else(|| {
            format!(
                "无效 Branch 编号：{input}。请输入 1–{}；Esc 返回主对话。",
                ordered.len()
            )
        })
}

pub fn event_summary(event: &Value) -> String {
    let seq = event["sequence"]
        .as_u64()
        .map(|n| format!("#{n:<4}"))
        .unwrap_or_else(|| "#?   ".into());
    let kind = event["event"].as_str().unwrap_or("event");
    let branch = event["branch_id"]
        .as_str()
        .map(short_id)
        .unwrap_or_default();

    let detail = match kind {
        "branch_created" => format!(
            "role={} parent={}",
            event["role"].as_str().unwrap_or("-"),
            event["parent_branch_id"]
                .as_str()
                .map(short_id)
                .unwrap_or_else(|| "root".into())
        ),
        "status_changed" => {
            let status = if let Some(s) = event["status"].as_str() {
                s.to_string()
            } else {
                event["status"].to_string()
            };
            match event["reason"].as_str() {
                Some(reason) if !reason.is_empty() => format!("{status} ({reason})"),
                _ => status,
            }
        }
        "authority_changed" => format!(
            "prev={}",
            event["previous_authority"]
                .as_str()
                .map(short_id)
                .unwrap_or_else(|| "none".into())
        ),
        "action_started" => format!(
            "{} {}",
            event["action_kind"].as_str().unwrap_or(""),
            event["name"].as_str().unwrap_or("")
        ),
        "tool_finished" => {
            let name = event["tool_name"].as_str().unwrap_or("tool");
            let status = event["status"].as_str().unwrap_or("-");
            match event["duration_ms"].as_u64() {
                Some(ms) => format!("{name} ({status}, {ms}ms)"),
                None => format!("{name} ({status})"),
            }
        }
        "model_usage" => {
            let model = event["model"]
                .as_str()
                .and_then(|m| m.rsplit('/').next())
                .unwrap_or("-");
            let tokens = event["total_tokens"]
                .as_u64()
                .map(|t| format!(" {t} tok"))
                .unwrap_or_default();
            let dur = event["duration_ms"]
                .as_u64()
                .map(|ms| format!(" {ms}ms"))
                .unwrap_or_default();
            format!("{model}{tokens}{dur}")
        }
        "settlement" => {
            let hit = if event["hit"].as_bool().unwrap_or(false) {
                "HIT"
            } else {
                "MISS"
            };
            let disp = event["disposition"].as_str().unwrap_or("");
            if disp.is_empty() {
                hit.into()
            } else {
                format!("{hit} ({disp})")
            }
        }
        "run_status" => {
            let running = if event["running"].as_bool().unwrap_or(false) {
                "running"
            } else {
                "idle"
            };
            let notice = event["notice"].as_str().unwrap_or("");
            if notice.is_empty() {
                running.into()
            } else {
                format!("{running} · {notice}")
            }
        }
        _ => String::new(),
    };

    match (branch.is_empty(), detail.is_empty()) {
        (true, true) => format!("{seq} {kind}"),
        (true, false) => format!("{seq} {kind}  {detail}"),
        (false, true) => format!("{seq} {kind}  [{branch}]"),
        (false, false) => format!("{seq} {kind}  [{branch}]  {detail}"),
    }
}

pub fn structured(value: &Value) -> String {
    fn fields(value: &Value, indent: &str, out: &mut String) {
        match value {
            Value::Object(values) => {
                for (key, value) in values {
                    out.push_str(&format!("{indent}{key}:\n"));
                    fields(value, &format!("{indent}  "), out);
                }
            }
            Value::Array(values) => {
                for value in values {
                    fields(value, indent, out);
                }
            }
            Value::String(text) => out.push_str(&format!("{indent}{text}\n")),
            _ => out.push_str(&format!("{indent}{value}\n")),
        }
    }
    let mut text = String::new();
    fields(value, "", &mut text);
    text
}
