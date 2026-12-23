use super::*;

// Branch fields omitted from the normal tree checkpoint but visible to settlement policies.
#[derive(Serialize, Deserialize)]
struct BranchFacts {
    active_actions: BTreeMap<String, ActionRecord>,
    action_facts: BTreeMap<String, ActionFinishedFact>,
    model_usage: Vec<ModelUsageFact>,
    policy_state: serde_json::Map<String, Value>,
    yielded_results: Vec<Value>,
    yield_boundary_results: Option<BTreeSet<String>>,
    action_reads_state: PathEvidence,
    action_writes_state: PathEvidence,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PathEvidence {
    Unknown,
    KnownEmpty,
    Observed,
    Truncated,
}

fn path_evidence(progress: &BranchProgress, writes: bool) -> PathEvidence {
    let observed = if writes {
        progress.action_writes.is_some()
    } else {
        progress.action_reads.is_some()
    };
    if !observed {
        return PathEvidence::Unknown;
    }
    let raw = progress.action_io_json(writes, None);
    if raw["truncated"] == true {
        PathEvidence::Truncated
    } else if raw["mounts"]
        .as_object()
        .is_some_and(|mounts| mounts.is_empty())
    {
        PathEvidence::KnownEmpty
    } else {
        PathEvidence::Observed
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SettlementSnapshot {
    tree: SpeculativeTree,
    branches: BTreeMap<String, BranchFacts>,
    finishing: bool,
}

impl SettlementSnapshot {
    pub(crate) fn capture(mut tree: SpeculativeTree) -> Self {
        let finishing = tree.task_finishing();
        let branches = tree
            .branches
            .iter_mut()
            .map(|(id, branch)| {
                (
                    id.clone(),
                    BranchFacts {
                        active_actions: std::mem::take(&mut branch.active_actions),
                        action_facts: std::mem::take(&mut branch.action_facts),
                        model_usage: std::mem::take(&mut branch.model_usage),
                        policy_state: std::mem::take(&mut branch.policy_state),
                        yielded_results: std::mem::take(&mut branch.yielded_results),
                        yield_boundary_results: branch.yield_boundary_results.take(),
                        action_reads_state: path_evidence(&branch.progress, false),
                        action_writes_state: path_evidence(&branch.progress, true),
                    },
                )
            })
            .collect();
        // The replayer only reads facts. Never serialize pending commands, unrelated feedback,
        // or previous policy answers as part of its input.
        tree.pending_work.clear();
        tree.completed_work.clear();
        tree.pending_commands.clear();
        tree.queued_prompts.clear();
        tree.pending_acceptance = None;
        tree.pending_model_admission = None;
        tree.agent_launch = None;
        Self {
            tree,
            branches,
            finishing,
        }
    }

    pub(crate) fn restore(self) -> io::Result<SpeculativeTree> {
        let mut tree = self.tree;
        if self.branches.len() != tree.branches.len() {
            return Err(io::Error::other("snapshot branch facts are incomplete"));
        }
        for (id, facts) in self.branches {
            let branch = tree
                .branches
                .get_mut(&id)
                .ok_or_else(|| io::Error::other(format!("snapshot missing branch {id}")))?;
            if facts.action_reads_state != path_evidence(&branch.progress, false)
                || facts.action_writes_state != path_evidence(&branch.progress, true)
            {
                return Err(io::Error::other(format!(
                    "snapshot action path state mismatch for {id}"
                )));
            }
            branch.active_actions = facts.active_actions;
            branch.action_facts = facts.action_facts;
            branch.model_usage = facts.model_usage;
            branch.policy_state = facts.policy_state;
            branch.yielded_results = facts.yielded_results;
            branch.yield_boundary_results = facts.yield_boundary_results;
        }
        if self.finishing {
            tree.finish_task();
        }
        Ok(tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_preserves_native_unknown_and_empty_path_projections() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("root", "test").unwrap();
        for known in [false, true] {
            let progress = &mut tree.branches.get_mut("root").unwrap().progress;
            progress.action_reads = known.then(Box::default);
            progress.action_writes = known.then(Box::default);
            let online = [
                progress.action_io_json(false, None),
                progress.action_io_json(true, None),
            ];
            let mut frozen =
                serde_json::to_value(SettlementSnapshot::capture(tree.clone())).unwrap();
            let restored = serde_json::from_value::<SettlementSnapshot>(frozen.clone())
                .unwrap()
                .restore()
                .unwrap();
            let progress = &restored.branches["root"].progress;
            assert_eq!(
                [
                    progress.action_io_json(false, None),
                    progress.action_io_json(true, None)
                ],
                online
            );
            assert_eq!(progress.action_reads.is_some(), known);
            assert_eq!(progress.action_writes.is_some(), known);
            frozen["branches"]["root"]["action_writes_state"] =
                serde_json::json!(if known { "unknown" } else { "known_empty" });
            assert!(
                serde_json::from_value::<SettlementSnapshot>(frozen)
                    .unwrap()
                    .restore()
                    .is_err()
            );
        }
    }
}
