use super::*;
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Transcript {
    #[serde(skip_serializing_if = "Option::is_none")]
    inherited: Option<String>,
    #[serde(default)]
    fork_len: usize,
    // Frozen settlement views share immutable payloads with the live transcript.
    entries: Vec<Arc<Value>>,
}

impl Transcript {
    fn inherited_len(&self) -> usize {
        if self.inherited.is_some() { self.fork_len } else { 0 }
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
                fork_len: len,
                entries: Vec::new(),
            },
        );
    }

    pub(super) fn append(&mut self, branch: String, entry: Value) {
        self.0.entry(branch).or_default().entries.push(Arc::new(entry));
    }

    // Each segment contributes only the entries visible at the descendant's fork.
    fn segments(&self, branch: &str, end: usize) -> impl Iterator<Item = &[Arc<Value>]> {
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
        self.prefix(branch, usize::MAX).map(Arc::as_ref)
    }

    fn prefix(&self, branch: &str, len: usize) -> impl Iterator<Item = &Arc<Value>> {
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
            .map(Arc::as_ref)
    }
}
