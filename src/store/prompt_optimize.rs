//! The composer prompt optimizer and the Settings prompt-template manager.
//!
//! The store owns the lifecycle: it snapshots the draft/target/config, spawns
//! the worker, and applies a result only when nothing it was built for moved.
//! The worker owns the blocking client calls and the skill-file read; the UI
//! only renders and dispatches.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use warp_agent_core::prompt_optimize::{
    PromptContextRole, PromptContextTurn, PromptTarget, cap_conversation_context, optimizer_effort,
};

impl Store {
    /// The optimizer configuration selected in Settings, or the named reason
    /// the wand cannot run. `enabled` is the master switch; while enabled, the
    /// model is the explicit switch: no model means no optimizer.
    pub fn prompt_optimizer_ready(
        &self,
    ) -> Result<prompt_optimize_worker::OptimizerRunConfig, &'static str> {
        let settings = &self.settings.prompt_optimizer;
        if !settings.enabled {
            return Err("The prompt optimizer is disabled in Settings.");
        }
        if !self.settings.harness_enabled(settings.harness.as_str()) {
            return Err("Enable the prompt optimizer harness in Settings.");
        }
        let model = settings
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or("Select a prompt optimizer model in Settings.")?;
        let known = self
            .model_infos
            .iter()
            .any(|info| info.harness == settings.harness && info.key == model);
        if !known {
            return Err(
                "The selected prompt optimizer model is unavailable. Choose one in Settings.",
            );
        }
        let variants = self
            .variants_by_model
            .get(model)
            .cloned()
            .unwrap_or_default();
        Ok(prompt_optimize_worker::OptimizerRunConfig {
            harness: settings.harness.as_str().to_string(),
            model: model.to_string(),
            variant: optimizer_effort(&variants),
        })
    }

    /// Whether this tile has an optimizer run in flight.
    pub fn prompt_optimizing(&self, tile_key: &str) -> bool {
        self.prompt_optimizes.contains_key(tile_key)
    }

    /// The target the skill writes for: the tile's harness, model and agent,
    /// with reasoning effort always `off`.
    fn prompt_target_for_tile(tile: &ChatTile) -> PromptTarget {
        let model = tile
            .selected_model
            .clone()
            .filter(|model| model != DEFAULT_MODEL_ENTRY && !model.trim().is_empty())
            .unwrap_or_else(|| {
                let short = tile.selected_model_short();
                if short.is_empty() || short == DEFAULT_MODEL_ENTRY {
                    "server default".into()
                } else {
                    short
                }
            });
        let agent = tile
            .selected_agent
            .clone()
            .filter(|agent| agent != DEFAULT_AGENT_ENTRY && !agent.trim().is_empty())
            .unwrap_or_else(|| "default".into());
        PromptTarget {
            harness: format!("{} [{}]", tile.harness.label(), tile.harness.as_str()),
            model,
            agent,
        }
    }

    /// The tile's recent user/assistant conversation, with consecutive parts of
    /// one role merged and the plugin's caps applied. Tool rows, reasoning and
    /// system notes are not conversation context for intent.
    fn prompt_context_for_tile(tile: &ChatTile) -> Vec<PromptContextTurn> {
        let mut turns: Vec<PromptContextTurn> = Vec::new();
        for item in &tile.items {
            let (role, text) = match item.as_ref() {
                ChatItem::UserMessage { text, .. } => (PromptContextRole::User, text),
                ChatItem::AssistantText { text, .. } => (PromptContextRole::Assistant, text),
                _ => continue,
            };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if let Some(last) = turns.last_mut()
                && last.role == role
            {
                last.text.push_str("\n\n");
                last.text.push_str(text);
            } else {
                turns.push(PromptContextTurn {
                    role,
                    text: text.to_string(),
                });
            }
        }
        cap_conversation_context(&turns)
    }

    /// One wand click: snapshot the draft/target/config and start the worker.
    pub fn optimize_prompt(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        if self.prompt_optimizes.contains_key(tile_key) {
            return;
        }
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let draft = tile.input.clone();
        if draft.trim().is_empty() {
            return;
        }
        let config = match self.prompt_optimizer_ready() {
            Ok(config) => config,
            Err(reason) => {
                self.tile_note(tile_key, reason, true, cx);
                self.repaint(cx);
                return;
            }
        };
        let Some(client) = self.client.clone() else {
            self.tile_note(
                tile_key,
                "Not connected to the runtime; the prompt was not optimized.",
                true,
                cx,
            );
            self.repaint(cx);
            return;
        };
        let target = Self::prompt_target_for_tile(tile);
        let context = Self::prompt_context_for_tile(tile);
        let token = self.next_prompt_optimize;
        self.next_prompt_optimize += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.prompt_optimizes.insert(
            tile_key.to_string(),
            PendingPromptOptimize {
                token,
                draft: draft.clone(),
                target: target.clone(),
                config: config.clone(),
                cancel: cancel.clone(),
            },
        );
        prompt_optimize_worker::spawn(
            client,
            self.runtime_tx.clone(),
            prompt_optimize_worker::PromptOptimizeRequest {
                tile_key: tile_key.to_string(),
                token,
                draft,
                target,
                context,
                config,
                cancel,
            },
        );
        self.repaint(cx);
    }

    /// Cancels one in-flight optimization; no late result will be applied.
    pub fn cancel_prompt_optimize(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        if self.cancel_prompt_optimize_for(tile_key) {
            self.repaint(cx);
        }
    }

    /// Removes and cancels the pending optimization without repainting (the
    /// caller is already changing the tile or the settings).
    pub(super) fn cancel_prompt_optimize_for(&mut self, tile_key: &str) -> bool {
        let Some(pending) = self.prompt_optimizes.remove(tile_key) else {
            return false;
        };
        pending.cancel.store(true, Ordering::SeqCst);
        true
    }

    /// Cancels every in-flight optimization, e.g. when the optimizer settings
    /// change or the settings page closes.
    pub fn cancel_all_prompt_optimizes(&mut self, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.prompt_optimizes);
        for pending in pending.values() {
            pending.cancel.store(true, Ordering::SeqCst);
        }
        if !pending.is_empty() {
            self.repaint(cx);
        }
    }

    /// Applies one optimizer worker result. The result belongs to this tile
    /// only when the token still matches and the draft, target and optimizer
    /// settings are unchanged.
    pub(super) fn on_prompt_optimize_outcome(
        &mut self,
        tile_key: &str,
        token: u64,
        outcome: prompt_optimize_worker::PromptOptimizeOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.prompt_optimizes.get(tile_key) else {
            return;
        };
        if pending.token != token {
            return;
        }
        let pending = self
            .prompt_optimizes
            .remove(tile_key)
            .expect("checked above");
        if matches!(
            outcome,
            prompt_optimize_worker::PromptOptimizeOutcome::Cancelled
        ) {
            self.repaint(cx);
            return;
        }
        let Some(tile) = self.tile_by_key(tile_key) else {
            return;
        };
        let current_target = Self::prompt_target_for_tile(tile);
        let settings_match = self
            .prompt_optimizer_ready()
            .is_ok_and(|config| config == pending.config);
        let draft_matches = tile.input == pending.draft;
        let target_matches = current_target == pending.target;
        let before = pending.draft;
        match outcome {
            prompt_optimize_worker::PromptOptimizeOutcome::Done(text) => {
                if !draft_matches {
                    self.tile_note(
                        tile_key,
                        "The draft changed while optimizing; the rewritten prompt was discarded.",
                        true,
                        cx,
                    );
                } else if !target_matches {
                    self.tile_note(
                        tile_key,
                        "The target model or harness changed while optimizing; the rewritten prompt was discarded.",
                        true,
                        cx,
                    );
                } else if !settings_match {
                    self.tile_note(
                        tile_key,
                        "The prompt optimizer settings changed; the rewritten prompt was discarded.",
                        true,
                        cx,
                    );
                } else if let Some(tile) = self.tile_by_key_mut(tile_key)
                    && text != before
                {
                    tile.set_input_direct(text.clone());
                    tile.reset_history();
                    tile.prompt_optimize_undo = Some(PromptOptimizeUndo {
                        before,
                        after: text,
                    });
                }
                self.repaint(cx);
            }
            prompt_optimize_worker::PromptOptimizeOutcome::Failed(error) => {
                self.tile_note(tile_key, &error, true, cx);
                self.repaint(cx);
            }
            prompt_optimize_worker::PromptOptimizeOutcome::Cancelled => {}
        }
    }

    /// One-click undo of the last optimizer rewrite. It applies only while the
    /// composer still holds exactly that rewritten text; an edited draft keeps
    /// its edits and the affordance has already gone away.
    pub fn undo_prompt_optimize(&mut self, tile_key: &str, cx: &mut Context<Self>) {
        let Some(tile) = self.tile_by_key_mut(tile_key) else {
            return;
        };
        let Some(undo) = tile.prompt_optimize_undo.take() else {
            return;
        };
        if tile.input != undo.after {
            return;
        }
        tile.set_input_direct(undo.before);
        tile.reset_history();
        self.repaint(cx);
    }

    // ---- Settings prompt-template manager ----

    /// The settled prompt-template state the skill manager renders.
    pub fn prompt_template_loaded(&self) -> Option<&prompt_template_worker::PromptTemplateLoaded> {
        self.prompt_template_loaded.as_ref()
    }

    /// Sends one prompt-template operation to the worker.
    pub fn prompt_template_io(&mut self, command: prompt_template_worker::PromptTemplateCommand) {
        let _ = self.prompt_template_tx.try_send(command);
    }

    /// Re-reads the skill from disk (settings opened or Edit pressed).
    pub fn refresh_prompt_template(&mut self) {
        self.prompt_template_io(prompt_template_worker::PromptTemplateCommand::Read);
    }

    pub fn prompt_template_read(&mut self) {
        self.prompt_template_io(prompt_template_worker::PromptTemplateCommand::Read);
    }

    pub fn prompt_template_write(&mut self, content: String) {
        self.prompt_template_io(prompt_template_worker::PromptTemplateCommand::Write(
            content,
        ));
    }

    pub fn prompt_template_reset(&mut self) {
        self.prompt_template_io(prompt_template_worker::PromptTemplateCommand::Reset);
    }

    pub fn prompt_template_open(&mut self) {
        self.prompt_template_io(prompt_template_worker::PromptTemplateCommand::Open);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_target_is_the_tile_harness_model_agent() {
        let mut tile = ChatTile::new(
            "t".into(),
            Some("openkodo/deepseek-v4.1-flash-1214".into()),
            Some("standard".into()),
            None,
        );
        tile.harness = crate::harness::HarnessId::new("opencode-v2");
        let target = Store::prompt_target_for_tile(&tile);
        assert_eq!(target.harness, "opencode v2 [opencode-v2]");
        assert_eq!(target.model, "openkodo/deepseek-v4.1-flash-1214");
        assert_eq!(target.agent, "standard");
    }
}
