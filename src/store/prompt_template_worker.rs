//! GUI-owned prompt-template worker.
//!
//! The Settings → Prompt optimizer skill manager reads, writes, resets and
//! opens one file-backed prompt template. Those are file operations, so they
//! run on this store-owned OS thread, never on the GPUI thread and never
//! through the agent runtime. Results return on the store's runtime outcome
//! lane.
//!
//! The template registry and file helpers are the shared kit's; this worker
//! only supplies Warp Agent's assistant directory and the one template set.

use super::RuntimeOutcome;
use crate::paths::AppPaths;
use warp_agent_core::prompt_optimize::{PROMPT_OPTIMIZER_ID, PROMPT_OPTIMIZER_TEMPLATES};
use warpui_kit_platform::prompt_template;

/// One prompt-template operation from the Settings skill manager.
pub enum PromptTemplateCommand {
    Read,
    Write(String),
    Reset,
    Open,
}

/// The settled on-disk state of the one template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptTemplateLoaded {
    pub id: String,
    pub content: String,
    pub customized: bool,
}

/// Spawn the worker thread and return the store's command sender.
pub(super) fn spawn(
    outcomes: async_channel::Sender<RuntimeOutcome>,
) -> async_channel::Sender<PromptTemplateCommand> {
    let (tx, rx) = async_channel::unbounded::<PromptTemplateCommand>();
    let _ = std::thread::Builder::new()
        .name("prompt-template".into())
        .spawn(move || {
            while let Ok(command) = rx.recv_blocking() {
                let outcome = run(command);
                if outcomes.send_blocking(outcome).is_err() {
                    break;
                }
            }
        });
    tx
}

fn run(command: PromptTemplateCommand) -> RuntimeOutcome {
    let dir = AppPaths::assistant_dir();
    let Some(template) = PROMPT_OPTIMIZER_TEMPLATES
        .iter()
        .find(|template| template.id == PROMPT_OPTIMIZER_ID)
    else {
        return RuntimeOutcome::PromptTemplateFailed {
            error: "The prompt optimizer template is missing.".into(),
        };
    };
    match command {
        PromptTemplateCommand::Read => loaded(&dir, template),
        PromptTemplateCommand::Write(content) => {
            if let Err(error) = prompt_template::write_template(&dir, template, &content) {
                tracing::warn!("prompt template write failed: {error}");
                return RuntimeOutcome::PromptTemplateFailed {
                    error: "The prompt optimizer skill could not be saved.".into(),
                };
            }
            loaded(&dir, template)
        }
        PromptTemplateCommand::Reset => {
            if let Err(error) = prompt_template::reset_template(&dir, template) {
                tracing::warn!("prompt template reset failed: {error}");
                return RuntimeOutcome::PromptTemplateFailed {
                    error: "The prompt optimizer skill could not be reset.".into(),
                };
            }
            loaded(&dir, template)
        }
        PromptTemplateCommand::Open => {
            // never hand the system editor a file that does not exist
            if prompt_template::read_template(&dir, template).is_none() {
                let _ = prompt_template::write_template(&dir, template, template.default);
            }
            let path = prompt_template::template_path(&dir, template);
            if let Err(error) = crate::services::open_folder(&path.to_string_lossy()) {
                tracing::warn!("prompt template open failed: {error}");
                return RuntimeOutcome::PromptTemplateFailed {
                    error: "The prompt optimizer skill file could not be opened.".into(),
                };
            }
            loaded(&dir, template)
        }
    }
}

fn loaded(dir: &std::path::Path, template: &prompt_template::PromptTemplate) -> RuntimeOutcome {
    let content = prompt_template::read_template(dir, template)
        .unwrap_or_else(|| template.default.to_string());
    let customized = prompt_template::is_customized(dir, template);
    RuntimeOutcome::PromptTemplateLoaded {
        id: template.id.to_string(),
        content,
        customized,
    }
}
