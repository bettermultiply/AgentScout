use super::SpeculativeTree;
use crate::control_plane::gateway::agent::protocol::{AgentCommand, AgentMessage, BranchRole};
use crate::control_plane::policy::CompiledPolicy;
use crate::protocol::contract::{DomainEffectRules, EffectBlocked, EffectMode};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct EffectRetries {
    actions: BTreeMap<(String, String), Action>,
    retired: BTreeSet<(String, String)>,
    promotions: BTreeMap<String, Promotion>,
    next_attempt: u64,
}

struct Promotion {
    version: u64,
    rules: DomainEffectRules,
    previous_rule: Option<String>,
}

struct Action {
    attempt_id: String,
    deadline: Instant,
    retries_left: u32,
    promotion: u64,
    blocked: Option<EffectBlocked>,
}

fn policy_rule<'a>(tree: &'a SpeculativeTree, branch_id: &str) -> Option<&'a str> {
    let branch = tree.branches.get(branch_id)?;
    if branch.role == BranchRole::Authority {
        return None;
    }
    tree.chances
        .get(branch.chance_id.as_ref()?)?
        .rule_name
        .as_deref()
}

impl EffectRetries {
    pub fn deadline(&self) -> Option<Instant> {
        self.actions
            .values()
            .filter(|action| action.blocked.is_some())
            .map(|action| action.deadline)
            .min()
    }

    pub fn report(
        &mut self,
        message: &AgentMessage,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        supported: bool,
    ) {
        match message {
            AgentMessage::EffectBlocked {
                branch_id,
                block,
                elapsed_ms,
                reported_at_ms,
                remaining_ms,
            } => {
                let rule = self
                    .promotions
                    .get(branch_id)
                    .filter(|promotion| block.resolve(&promotion.rules) != EffectMode::Block)
                    .map_or_else(
                        || policy_rule(tree, branch_id),
                        |promotion| promotion.previous_rule.as_deref(),
                    );
                let configured = policy
                    .filesystem_retry(rule)
                    .or_else(|| policy.filesystem_retry(None))
                    .filter(|_| supported && block.retryable);
                let key = (branch_id.clone(), block.action_id.clone());
                if self.retired.contains(&key) {
                    return;
                }
                let action = self.actions.entry(key).or_insert_with(|| {
                    let transit = reported_at_ms.map_or(0, |reported| {
                        super::execution::now_ms().saturating_sub(reported)
                    });
                    let budget = configured.map_or(0, |retry| {
                        u64::from(retry.timeout_ms).saturating_sub(*elapsed_ms)
                    });
                    let remaining = budget.min(remaining_ms.unwrap_or(u64::MAX)).saturating_sub(transit);
                    Action {
                        attempt_id: block.attempt_id.clone(),
                        deadline: Instant::now() + Duration::from_millis(remaining),
                        retries_left: configured.map_or(0, |retry| retry.max_retries),
                        promotion: 0,
                        blocked: None,
                    }
                });
                if action.attempt_id == block.attempt_id && action.blocked.is_none() {
                    action.blocked = Some(block.clone());
                }
            }
            AgentMessage::EffectActionFinished {
                branch_id,
                action_id,
            } => {
                let key = (branch_id.clone(), action_id.clone());
                self.actions.remove(&key);
                if tree.branches.contains_key(branch_id) {
                    self.retired.insert(key);
                }
            }
            _ => {}
        }
    }

    pub fn progress(
        &mut self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        promoted: Vec<(String, Option<String>)>,
        commands: &mut Vec<AgentCommand>,
    ) {
        for (branch, previous_rule) in promoted {
            let rules = policy.domain_effect_rules(policy_rule(tree, &branch));
            let version = self
                .promotions
                .get(&branch)
                .map_or(1, |promotion| promotion.version + 1);
            self.promotions.insert(
                branch,
                Promotion {
                    version,
                    rules,
                    previous_rule,
                },
            );
        }
        self.promotions
            .retain(|branch, _| tree.branches.contains_key(branch));
        self.retired
            .retain(|(branch, _)| tree.branches.contains_key(branch));
        let now = Instant::now();
        let cancelled: Vec<_> = commands
            .iter()
            .filter_map(|command| match command {
                AgentCommand::Abort { branch_id, .. }
                | AgentCommand::Discard { branch_id, .. }
                | AgentCommand::Cleanup { branch_id, .. } => Some(branch_id.clone()),
                _ => None,
            })
            .collect();
        self.actions.retain(|key, action| {
            let (branch, id) = key;
            let live = tree.effect_retry_allowed(branch) && !cancelled.contains(branch);
            let Some(block) = &action.blocked else {
                if !live {
                    self.retired.insert(key.clone());
                }
                return live;
            };
            let location = block.path.as_deref().unwrap_or("(unknown path)");
            let remaining = action.deadline.saturating_duration_since(now).as_millis() as u64;
            let mut next = None;
            let (status, reason) = if !live {
                (Some("cancelled"), Some("Filesystem action cancelled".into()))
            } else if action.retries_left == 0 {
                (Some("failed"), Some(format!("Filesystem policy blocked {} at {location}; automatic retry unavailable or exhausted", block.domain)))
            } else if remaining == 0 {
                (Some("timed_out"), Some("Filesystem retry deadline expired".into()))
            } else if let Some(promotion) = self.promotions.get(branch).filter(|promotion| promotion.version > action.promotion) {
                action.promotion = promotion.version;
                match block.resolve(&promotion.rules) {
                    EffectMode::Allow => {
                        self.next_attempt += 1;
                        let attempt_id = format!("effect-retry-{}", self.next_attempt);
                        action.attempt_id.clone_from(&attempt_id);
                        action.retries_left -= 1;
                        next = Some(attempt_id);
                        (None, None)
                    }
                    EffectMode::Deny => (Some("failed"), Some(format!("Filesystem policy denied {} at {location} after promotion", block.domain))),
                    _ => return true,
                }
            } else {
                return true;
            };
            commands.push(AgentCommand::ResolveEffectBlock {
                branch_id: branch.clone(),
                action_id: id.clone(),
                blocked_attempt_id: block.attempt_id.clone(),
                expires_at_ms: next.as_ref().map(|_| super::execution::now_ms().saturating_add(remaining)),
                attempt_id: next,
                status: status.map(str::to_owned),
                reason,
            });
            action.blocked = None;
            if status.is_some() {
                self.retired.insert(key.clone());
            }
            status.is_none()
        });
    }
}
