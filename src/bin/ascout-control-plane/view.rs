use super::ui::{ObservedBranch, ObservedTree};
use ascout::control_plane::gateway::agent::protocol::{BlockedReason, BranchRole};
use ascout::control_plane::speculative_tree::{BranchStatus, CleanupState};
use serde_json::Value;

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
    input
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| tree.branches.keys().nth(n))
        .cloned()
        .ok_or_else(|| {
            format!(
                "无效 Branch 编号：{input}。请输入 1–{}；Esc 返回主对话。",
                tree.branches.len()
            )
        })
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
