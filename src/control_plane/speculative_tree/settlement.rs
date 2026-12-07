use super::*;
use serde_json::json;
use crate::control_plane::observation::{ObservationAmount, ObservationContent};

impl SpeculativeTree {
    pub(super) fn record_reused_tool_durations(
        &mut self,
        candidate: &str,
        part: &PartialDisposition,
    ) {
        let Some(reuse) = part.reuse.as_ref() else {
            return;
        };
        let total_ms: u64 = {
            let Some(branch) = self.branches.get(candidate) else {
                return;
            };
            reuse
                .iter()
                .filter_map(|mapping| branch.action_facts.get(&mapping.source_action_id))
                .filter_map(|fact| {
                    fact.started_at_ms
                        .and_then(|start| fact.timestamp_ms.checked_sub(start))
                })
                .sum()
        };
        if total_ms > 0
            && let Some(speculation) = self
                .branches
                .get_mut(candidate)
                .and_then(|branch| branch.speculation.as_mut())
        {
            speculation.record_reused_tool_duration(total_ms);
        }
    }

    pub(super) fn maybe_settle_not_selected(&mut self, chance_id: &str) -> io::Result<()> {
        let Some(chance) = self.chances.get(chance_id) else {
            return Ok(());
        };
        if !matches!(
            chance.stage,
            ChanceStage::Discarded(DiscardedReason::NotSelected | DiscardedReason::Failed)
        ) || !chance.branch_ids.is_empty()
            || chance.timing.not_selected_settled
        {
            return Ok(());
        }
        let Some(admit_stall_ms) = chance.timing.admit_stall_ms else {
            return Ok(());
        };
        let parent_branch_id = chance.parent_branch_id.clone();
        self.chance_mut(chance_id)?.timing.not_selected_settled = true;
        self.observe(ObservationContent::Settlement {
            branch_id: parent_branch_id,
            hit: false,
            disposition: Some("NotSelected".into()),
            time_ms: measured(-(admit_stall_ms as f64)),
            money: missing(),
            currency: None,
            validation_duration_ms: None,
        });
        Ok(())
    }

    pub(super) fn queue_settlement(&mut self, branch_id: &str, hit: bool) -> io::Result<()> {
        self.queue_disposition_settlement(branch_id, hit, if hit { "Promote" } else { "Discard" })
    }

    pub(super) fn queue_disposition_settlement(
        &mut self,
        branch_id: &str,
        hit: bool,
        disposition: &str,
    ) -> io::Result<()> {
        if let Some(speculation) = self
            .branches
            .get_mut(branch_id)
            .and_then(|branch| branch.speculation.as_mut())
        {
            if speculation.settled {
                return Ok(());
            }
            speculation.timing.end_stall(std::time::Instant::now());
        } else {
            return Ok(());
        }
        let (kind, validation_duration_ms, reused_tool_duration_ms) = {
            let speculation = self.branches[branch_id]
                .speculation
                .as_ref()
                .expect("speculation exists");
            (
                speculation.kind,
                speculation.validation_duration_ms,
                speculation.reused_tool_duration_ms,
            )
        };
        let branch = self.branch(branch_id)?;
        let chance_id = branch.chance_id.clone();
        let (time_ms, money, currency) = if disposition == "Salvage" {
            self.salvage_settlement(branch, hit, reused_tool_duration_ms)
        } else if hit {
            self.hit_settlement(branch, kind)
        } else {
            self.miss_settlement(branch)
        };
        self.branches
            .get_mut(branch_id)
            .unwrap()
            .speculation
            .as_mut()
            .expect("speculation exists")
            .settled = true;
        if let Some((trace, chance_id)) = self.task_end_trace.as_mut().zip(chance_id) {
            if trace.settlements.len() < 512 || trace.settlements.contains_key(&chance_id) {
                let settlements = trace.settlements.entry(chance_id).or_default();
                if settlements.len() < 8 {
                    settlements.push(json!({"branch_id": branch_id, "disposition": disposition,
                        "time_saved_ms": time_ms.measured, "cost_saved": money.measured, "currency": currency}));
                }
            }
        }
        self.observe(ObservationContent::Settlement {
            branch_id: branch_id.into(),
            hit,
            disposition: Some(disposition.into()),
            time_ms,
            money,
            currency,
            validation_duration_ms,
        });
        Ok(())
    }

    fn hit_overhead_ms(&self, branch: &BranchRecord) -> Option<u64> {
        let speculation = branch.speculation.as_ref()?;
        if let Some(startup) = speculation.timing.first_action_startup_ms {
            return Some(startup.saturating_add(speculation.timing.stall_ms));
        }
        let admitted_at = branch
            .chance_id
            .as_deref()
            .and_then(|id| self.chances.get(id))
            .and_then(|chance| chance.timing.admitted_at)?;
        u64::try_from(admitted_at.elapsed().as_millis()).ok()
    }

    fn hit_settlement(
        &self,
        branch: &BranchRecord,
        kind: Option<ActionKind>,
    ) -> (ObservationAmount, ObservationAmount, Option<String>) {
        let overhead_ms = self.hit_overhead_ms(branch);
        match kind {
            Some(ActionKind::ToolExecution) => {
                // 权威工具真实耗时 = ActionFinished - ActionStarted，避免把准入停顿误算为省时。
                let tool_duration = self
                    .chance_parent(branch)
                    .or(branch.parent_branch_id.as_deref())
                    .and_then(|parent| self.branches.get(parent))
                    .and_then(|parent| {
                        branch
                            .execution_position
                            .operation_id
                            .as_ref()
                            .and_then(|operation| parent.action_facts.get(operation))
                    })
                    .and_then(|fact| {
                        fact.started_at_ms
                            .and_then(|start| fact.timestamp_ms.checked_sub(start))
                    });
                let time = tool_duration
                    .zip(overhead_ms)
                    .map(|(duration, overhead)| measured(duration as f64 - overhead as f64))
                    .unwrap_or_else(missing);
                (time, missing(), None)
            }
            Some(ActionKind::ModelInference) => {
                let operation = branch.execution_position.operation_id.as_deref();
                let fast = Self::fast_model_usage(branch, operation);
                let authority = self
                    .chance_parent(branch)
                    .or(branch.parent_branch_id.as_deref())
                    .zip(operation)
                    .and_then(|(parent, operation)| {
                        self.branches
                            .get(parent)?
                            .model_usage
                            .iter()
                            .find(|usage| usage.action_id.as_deref() == Some(operation))
                    });
                match (fast, authority) {
                    (Some(fast), Some(authority)) => {
                        let time = authority
                            .duration_ms
                            .zip(fast.duration_ms)
                            .zip(overhead_ms)
                            .map(|((authority, fast), overhead)| {
                                measured(authority as f64 - fast as f64 - overhead as f64)
                            })
                            .unwrap_or_else(missing);
                        let money = authority
                            .cost
                            .zip(fast.cost)
                            .map(|(authority, fast)| measured(authority - fast))
                            .unwrap_or_else(missing);
                        let currency = currency_of(&money);
                        (time, money, currency)
                    }
                    (Some(fast), None) => {
                        // 仅校验器省掉权威调用时：估计省时与实测系统开销严格分轨，不混加。
                        let time = ObservationAmount {
                            measured: overhead_ms.map(|overhead| -(overhead as f64)),
                            estimated: fast.duration_ms.map(|duration| duration as f64),
                        };
                        let money = fast.cost.map(estimated).unwrap_or_else(missing);
                        let currency = currency_of(&money);
                        (time, money, currency)
                    }
                    _ => (missing(), missing(), None),
                }
            }
            _ => (missing(), missing(), None),
        }
    }

    fn fast_model_usage<'a>(
        branch: &'a BranchRecord,
        operation: Option<&str>,
    ) -> Option<&'a ModelUsageFact> {
        let usages = &branch.model_usage;
        if let Some(usage) = operation.and_then(|operation| {
            usages
                .iter()
                .find(|usage| usage.action_id.as_deref() == Some(operation))
        }) {
            return Some(usage);
        }
        let mut values = usages.iter();
        let only = values.next()?;
        values.next().is_none().then_some(only)
    }

    fn causal_miss_overhead_ms(&self, branch: &BranchRecord) -> Option<u64> {
        let chance_id = branch.chance_id.as_deref()?;
        let chance = self.chances.get(chance_id)?;
        let is_causal_owner = match chance.timing.released_by_branch_id.as_deref() {
            Some(owner) => owner == branch.branch_id,
            None => {
                chance.stage.is_terminal()
                    && !matches!(chance.stage, ChanceStage::Accepted(_))
                    && chance.branch_ids.last().map(String::as_str)
                        == Some(branch.branch_id.as_str())
            }
        };
        if !is_causal_owner {
            return None;
        }
        chance.timing.total_authority_overhead_ms()
    }

    fn salvage_settlement(
        &self,
        branch: &BranchRecord,
        hit: bool,
        reused_tool_duration_ms: Option<u64>,
    ) -> (ObservationAmount, ObservationAmount, Option<String>) {
        // Salvage 不切换权威主线：实测开销记入 measured，复用工具的估计省时记入 estimated。
        let time = ObservationAmount {
            measured: self
                .causal_miss_overhead_ms(branch)
                .map(|overhead| -(overhead as f64)),
            estimated: reused_tool_duration_ms.map(|duration| duration as f64),
        };
        let money = if hit {
            missing()
        } else {
            Self::candidate_cost_loss(branch)
        };
        let currency = currency_of(&money);
        (time, money, currency)
    }

    fn miss_settlement(
        &self,
        branch: &BranchRecord,
    ) -> (ObservationAmount, ObservationAmount, Option<String>) {
        let time = self
            .causal_miss_overhead_ms(branch)
            .map(|overhead| measured(-(overhead as f64)))
            .unwrap_or_else(missing);
        let money = Self::candidate_cost_loss(branch);
        let currency = currency_of(&money);
        (time, money, currency)
    }

    fn candidate_cost_loss(branch: &BranchRecord) -> ObservationAmount {
        // 缺少任一调用的费用时，累计费用未知。
        let costs = (!branch.model_usage.is_empty())
            .then(|| {
                branch
                    .model_usage
                    .iter()
                    .map(|usage| usage.cost)
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        costs
            .map(|costs| measured(-costs.iter().sum::<f64>()))
            .unwrap_or_else(missing)
    }
}

/// Pi SDK 的 `usage.cost.total` 以美元计费；只有金额存在时才写出币种。
const CURRENCY: &str = "USD";

fn measured(value: f64) -> ObservationAmount {
    ObservationAmount {
        measured: Some(value),
        estimated: None,
    }
}

fn estimated(value: f64) -> ObservationAmount {
    ObservationAmount {
        measured: None,
        estimated: Some(value),
    }
}

fn missing() -> ObservationAmount {
    ObservationAmount {
        measured: None,
        estimated: None,
    }
}

fn currency_of(money: &ObservationAmount) -> Option<String> {
    (money.measured.is_some() || money.estimated.is_some()).then(|| CURRENCY.to_string())
}
