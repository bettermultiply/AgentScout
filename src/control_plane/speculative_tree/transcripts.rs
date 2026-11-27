use super::*;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "TranscriptSnapshot")]
struct Transcript {
    #[serde(skip_serializing_if = "Option::is_none")]
    inherited: Option<String>,
    // Keep the fork boundary after materialization. Older snapshots lack it.
    #[serde(skip_serializing_if = "Option::is_none")]
    fork_len: Option<usize>,
    entries: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TranscriptSnapshot {
    Segmented {
        inherited: Option<String>,
        fork_len: Option<usize>,
        entries: Vec<Value>,
    },
    Flat(Vec<Value>),
}

impl From<TranscriptSnapshot> for Transcript {
    fn from(snapshot: TranscriptSnapshot) -> Self {
        match snapshot {
            TranscriptSnapshot::Segmented {
                inherited,
                fork_len,
                entries,
            } => Self {
                inherited,
                fork_len,
                entries,
            },
            TranscriptSnapshot::Flat(entries) => Self {
                entries,
                ..Self::default()
            },
        }
    }
}

impl Transcript {
    fn inherited_len(&self) -> usize {
        self.inherited.as_ref().and(self.fork_len).unwrap_or(0)
    }

    fn len(&self) -> usize {
        self.inherited_len() + self.entries.len()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Transcripts(BTreeMap<String, Transcript>);

impl Transcripts {
    pub(super) fn fork(&mut self, branch: &str, parent: &str) {
        let len = self.0.get(parent).map_or(0, Transcript::len);
        self.0.insert(
            branch.into(),
            Transcript {
                inherited: (len > 0).then(|| parent.into()),
                fork_len: Some(len),
                entries: Vec::new(),
            },
        );
    }

    pub(super) fn append(&mut self, branch: String, entry: Value) {
        self.0.entry(branch).or_default().entries.push(entry);
    }

    // Each segment contributes only the entries visible at the descendant's fork.
    fn segments(&self, branch: &str, end: usize) -> impl Iterator<Item = &[Value]> {
        std::iter::successors(
            self.0
                .get(branch)
                .map(|history| (history, end.min(history.len()))),
            |(history, end)| {
                let parent = self.0.get(history.inherited.as_deref()?)?;
                Some((parent, (*end).min(history.inherited_len())))
            },
        )
        .map(|(history, end)| &history.entries[..end.saturating_sub(history.inherited_len())])
    }

    pub(super) fn history(&self, branch: &str) -> impl Iterator<Item = &Value> {
        self.prefix(branch, usize::MAX)
    }

    fn prefix(&self, branch: &str, len: usize) -> impl Iterator<Item = &Value> {
        self.segments(branch, len)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .flatten()
    }

    pub(super) fn materialize(&mut self, branch: &str) {
        let Some(history) = self.0.get(branch) else {
            return;
        };
        let Some(parent) = history.inherited.as_deref() else {
            return;
        };
        let mut entries = Vec::with_capacity(history.len());
        entries.extend(self.prefix(parent, history.inherited_len()).cloned());
        let history = self.0.get_mut(branch).unwrap();
        entries.append(&mut history.entries);
        history.entries = entries;
        history.inherited = None;
    }

    pub(super) fn validate(&self, branches: &BTreeMap<String, BranchRecord>) -> io::Result<()> {
        let valid = self.0.iter().all(|(id, history)| {
            let prefix_len = history.inherited_len();
            if let Some(parent) = &history.inherited {
                prefix_len > 0
                    && prefix_len.checked_add(history.entries.len()).is_some()
                    && self.0.get(parent).is_some_and(|prefix| {
                        prefix.inherited_len().saturating_add(prefix.entries.len()) >= prefix_len
                    })
                    && branches
                        .get(id)
                        .zip(branches.get(parent))
                        .is_some_and(|(child, parent)| parent.generation < child.generation)
            } else {
                history
                    .fork_len
                    .is_none_or(|len| len <= history.entries.len())
            }
        });
        if !valid {
            return Err(invalid_input("invalid recovery transcript prefix"));
        }
        Ok(())
    }

    pub(super) fn remove(&mut self, branch: &str) {
        let children: Vec<_> = self
            .0
            .iter()
            .filter(|(_, history)| history.inherited.as_deref() == Some(branch))
            .map(|(child, _)| child.clone())
            .collect();
        for child in children {
            self.materialize(&child);
        }
        self.0.remove(branch);
    }
}

impl SpeculativeTree {
    pub(crate) fn validate_recovery_transcripts(&self) -> io::Result<()> {
        self.transcripts.validate(&self.branches)
    }
    pub(crate) fn transcript_history(&self, branch: &str) -> impl Iterator<Item = &Value> {
        self.transcripts.history(branch)
    }

    pub(crate) fn recent_transcript(
        &self,
        branch: &str,
        max_entries: usize,
    ) -> impl Iterator<Item = &Value> {
        self.transcripts
            .segments(branch, usize::MAX)
            .flat_map(|entries| entries.iter().rev())
            .take(max_entries)
    }

    pub(crate) fn transcript_delta(&self, branch: &str, parent: Option<&str>) -> &[Value] {
        let Some(history) = self.transcripts.0.get(branch) else {
            return &[];
        };
        let start = match history.fork_len {
            _ if history.inherited.is_some() => 0,
            Some(fork_len) => fork_len,
            // Preserve the old comparison for flat checkpoints without a fork boundary.
            None => history
                .entries
                .iter()
                .zip(
                    parent
                        .into_iter()
                        .flat_map(|id| self.transcripts.history(id)),
                )
                .take_while(|(entry, parent_entry)| entry == parent_entry)
                .count(),
        };
        &history.entries[start..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn candidate_transcript_shares_frozen_prefix_across_recovery_and_removal() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("root", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: "root".into(),
        })
        .unwrap();
        tree.transcripts.append("root".into(), json!("root entry"));
        let chance = tree
            .admit_chance("root", "op", "read", json!({}), None, Some(1))
            .unwrap();
        let AgentCommand::StartCandidate {
            branch_id: child,
            history,
            ..
        } = tree.start_candidate(&chance, json!(null)).unwrap()
        else {
            unreachable!()
        };
        assert!(tree.transcripts.0[&child].entries.is_empty());
        assert_eq!(history, [json!("root entry")]);
        assert!(std::ptr::eq(
            tree.transcript_history(&child).next().unwrap(),
            tree.transcript_history("root").next().unwrap(),
        ));

        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: child.clone(),
        })
        .unwrap();
        tree.transcripts.append(child.clone(), json!("child entry"));
        let chance = tree
            .admit_chance(&child, "nested", "read", json!({}), None, Some(2))
            .unwrap();
        let AgentCommand::StartCandidate {
            branch_id: grandchild,
            ..
        } = tree.start_candidate(&chance, json!(null)).unwrap()
        else {
            unreachable!()
        };
        tree.transcripts.append("root".into(), json!("late root"));
        tree.transcripts.append(child.clone(), json!("late child"));
        tree.transcripts
            .append(grandchild.clone(), json!("grandchild entry"));

        let mut restored: SpeculativeTree =
            serde_json::from_value(serde_json::to_value(&tree).unwrap()).unwrap();
        restored.validate_recovery_transcripts().unwrap();
        let recent = |tree: &SpeculativeTree, n| {
            tree.recent_transcript(&grandchild, n)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            recent(&restored, 2),
            [json!("grandchild entry"), json!("child entry")]
        );
        // Archive the transcript independently of the structural branch links.
        restored.transcripts.remove("root");
        restored.validate_recovery_transcripts().unwrap();
        assert_eq!(
            recent(&restored, 3),
            [
                json!("grandchild entry"),
                json!("child entry"),
                json!("root entry")
            ]
        );
        assert_eq!(
            restored.transcript_delta(&child, None),
            [json!("child entry"), json!("late child")]
        );
    }

    #[test]
    fn legacy_flat_transcript_keeps_history_and_candidate_delta() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.transcripts =
            serde_json::from_value(json!({"root":["prompt"], "child":["prompt", "reply"]}))
                .unwrap();
        assert_eq!(
            tree.transcript_delta("child", Some("root")),
            [json!("reply")]
        );
        assert_eq!(
            tree.recent_transcript("child", 2)
                .cloned()
                .collect::<Vec<_>>(),
            [json!("reply"), json!("prompt")]
        );
    }
}
