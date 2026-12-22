use super::SpeculativeTree;
use crate::control_plane::gateway::agent::protocol::{AgentCommand, AgentMessage, UiPrompt};
use crate::control_plane::observation::ObservationContent;
use serde_json::Value;
use std::{collections::BTreeMap, io};

#[derive(Default)]
pub(crate) struct Interaction {
    ui_prompts: BTreeMap<String, (String, UiPrompt, bool)>,
    command_catalog: Option<Value>,
    ui_commands: Vec<AgentCommand>,
    pub(super) observations: Vec<ObservationContent>,
    pub(super) full_promotions: Vec<String>,
}

impl Interaction {
    pub fn agent(&mut self, tree: &SpeculativeTree, message: AgentMessage) -> Vec<AgentCommand> {
        match message {
            AgentMessage::UiPromptRequested {
                branch_id,
                prompt_id,
                prompt,
            } => self.handle_ui_prompt_requested(tree, branch_id, prompt_id, prompt),
            AgentMessage::UiPromptCancelled {
                branch_id,
                prompt_id,
            } => {
                if self
                    .ui_prompts
                    .get(&prompt_id)
                    .is_some_and(|(owner, _, _)| owner == &branch_id)
                {
                    self.close_ui_prompt(&prompt_id, true, Some("Agent cancelled prompt".into()));
                }
                vec![]
            }
            AgentMessage::UiNotification {
                branch_id,
                text,
                level,
            } => {
                if tree.authority_branch_id() == Some(branch_id.as_str()) {
                    self.observations.push(ObservationContent::UiNotification {
                        branch_id,
                        text,
                        level,
                    });
                }
                vec![]
            }
            AgentMessage::CommandsListed {
                branch_id,
                request_id,
                commands,
            } => {
                if request_id == "startup" && tree.authority_branch_id() == Some(branch_id.as_str())
                {
                    if self.command_catalog.is_some() {
                        return vec![];
                    }
                    self.command_catalog = Some(commands.clone());
                    self.observations.push(ObservationContent::CommandsListed {
                        branch_id,
                        request_id,
                        commands,
                    });
                }
                vec![]
            }
            _ => unreachable!("non-interaction Agent message"),
        }
    }

    pub(super) fn reveal_prompts(&mut self, branch_id: &str) {
        for (prompt_id, (owner, prompt, visible)) in &mut self.ui_prompts {
            if owner == branch_id && !*visible {
                *visible = true;
                self.observations
                    .push(ObservationContent::UiPromptRequested {
                        branch_id: branch_id.into(),
                        prompt_id: prompt_id.clone(),
                        prompt: prompt.clone(),
                    });
            }
        }
    }

    pub fn drain_observations(&mut self) -> Vec<ObservationContent> {
        std::mem::take(&mut self.observations)
    }

    pub fn drain_ui_commands(&mut self) -> Vec<AgentCommand> {
        std::mem::take(&mut self.ui_commands)
    }

    fn close_ui_prompt(&mut self, id: &str, cancelled: bool, reason: Option<String>) {
        if let Some((branch_id, _, visible)) = self.ui_prompts.remove(id) {
            if visible {
                self.observations
                    .push(ObservationContent::UiPromptResolved {
                        branch_id,
                        prompt_id: id.into(),
                        cancelled,
                        reason,
                    });
            }
        }
    }

    pub(super) fn cancel_ui_prompts(&mut self, branch: Option<&str>, reason: &str) {
        let ids: Vec<_> = self
            .ui_prompts
            .iter()
            .filter(|(_, (owner, _, _))| branch.is_none_or(|branch| owner == branch))
            .map(|(id, (owner, _, _))| (id.clone(), owner.clone()))
            .collect();
        for (prompt_id, branch_id) in ids {
            self.close_ui_prompt(&prompt_id, true, Some(reason.into()));
            self.ui_commands.push(AgentCommand::UiPromptAnswer {
                branch_id,
                prompt_id,
                answer: Value::Null,
                cancelled: true,
                reason: Some(reason.into()),
            });
        }
    }

    pub fn answer_ui_prompt(
        &mut self,
        tree: &SpeculativeTree,
        prompt_id: String,
        answer: Value,
        cancelled: bool,
    ) -> io::Result<AgentCommand> {
        let (branch_id, prompt, _) = self
            .ui_prompts
            .get(&prompt_id)
            .ok_or_else(|| invalid_input("Unknown, already answered or cancelled prompt_id"))?;
        if tree.is_stopping() || tree.authority_branch_id() != Some(branch_id.as_str()) {
            return Err(invalid_input(
                "Prompt does not belong to the current authority",
            ));
        }
        if !cancelled
            && !match prompt.kind.as_str() {
                "confirm" => answer.is_boolean(),
                "select" => answer
                    .as_str()
                    .is_some_and(|s| prompt.options.iter().any(|o| o == s)),
                "input" | "editor" | "secret" => answer.is_string(),
                _ => false,
            }
        {
            return Err(invalid_input("Invalid answer for this prompt"));
        }
        let branch_id = branch_id.clone();
        self.close_ui_prompt(&prompt_id, cancelled, None);
        Ok(AgentCommand::UiPromptAnswer {
            branch_id,
            prompt_id,
            answer,
            cancelled,
            reason: None,
        })
    }

    pub fn get_commands(&mut self, tree: &SpeculativeTree, request_id: String) -> io::Result<()> {
        let branch_id = tree
            .authority_branch_id()
            .ok_or_else(|| invalid_input("No authority session"))?;
        if let Some(commands) = &self.command_catalog {
            self.observations.push(ObservationContent::CommandsListed {
                branch_id: branch_id.into(),
                request_id,
                commands: commands.clone(),
            });
        }
        Ok(())
    }
    fn handle_ui_prompt_requested(
        &mut self,
        tree: &SpeculativeTree,
        branch_id: String,
        prompt_id: String,
        prompt: UiPrompt,
    ) -> Vec<AgentCommand> {
        let cancel = |reason: &str| {
            vec![AgentCommand::UiPromptAnswer {
                branch_id: branch_id.clone(),
                prompt_id: prompt_id.clone(),
                answer: Value::Null,
                cancelled: true,
                reason: Some(reason.into()),
            }]
        };
        if !matches!(
            prompt.kind.as_str(),
            "confirm" | "select" | "input" | "editor" | "secret"
        ) {
            return cancel("Unsupported text prompt kind");
        }
        let Ok(branch) = tree.branch(&branch_id) else {
            return cancel("Unknown Branch");
        };
        if tree.is_stopping() || branch.status.is_discarded() {
            return cancel("Branch is closing");
        }
        if self.ui_prompts.contains_key(&prompt_id) {
            // The Agent reuses prompt ids; close the recorded prompt
            // first so the reused id does not stay answerable.
            self.close_ui_prompt(&prompt_id, true, Some("Duplicate prompt_id".into()));
            return cancel("Duplicate prompt_id");
        }
        let visible = tree.authority_branch_id() == Some(branch_id.as_str());
        if visible {
            self.observations
                .push(ObservationContent::UiPromptRequested {
                    branch_id: branch_id.clone(),
                    prompt_id: prompt_id.clone(),
                    prompt: prompt.clone(),
                });
        }
        self.ui_prompts
            .insert(prompt_id, (branch_id, prompt, visible));
        vec![]
    }
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
