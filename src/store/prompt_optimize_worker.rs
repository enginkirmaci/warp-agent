//! The prompt-optimizer run worker.
//!
//! One wand click starts one hidden background `run-prompt` and polls its
//! durable `run` snapshot until it settles. The worker owns all blocking client
//! calls and the skill-file read; the store applies the extracted text only
//! after checking that the draft, target and optimizer settings are unchanged.
//!
//! Prompt and answer text never leave this module except as the final rewrite
//! delivered to the store; they are never logged.

use super::RuntimeOutcome;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use warp_agent_core::prompt_optimize::{
    self, PromptContextTurn, PromptOptimizeError, PromptTarget,
};

/// How long one optimization may take, including the model turn.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How often the worker asks the runtime for the run's state.
const POLL: Duration = Duration::from_millis(250);

/// The optimizer model configuration selected in Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptimizerRunConfig {
    pub harness: String,
    pub model: String,
    pub variant: Option<String>,
}

/// One optimizer request from the store.
pub struct PromptOptimizeRequest {
    pub tile_key: String,
    pub token: u64,
    pub draft: String,
    pub target: PromptTarget,
    pub context: Vec<PromptContextTurn>,
    pub config: OptimizerRunConfig,
    pub cancel: Arc<AtomicBool>,
}

/// The bounded outcome the worker hands back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptOptimizeOutcome {
    Done(String),
    Failed(String),
    Cancelled,
}

/// Spawn one worker for one wand click.
pub(super) fn spawn(
    client: crate::client::ClientSender,
    outcomes: async_channel::Sender<RuntimeOutcome>,
    request: PromptOptimizeRequest,
) {
    let _ = std::thread::Builder::new()
        .name("prompt-optimize".into())
        .spawn(move || {
            let outcome = run(&client, &request);
            let _ = outcomes.send_blocking(RuntimeOutcome::PromptOptimize {
                tile_key: request.tile_key,
                token: request.token,
                outcome,
            });
        });
}

fn run(
    client: &crate::client::ClientSender,
    request: &PromptOptimizeRequest,
) -> PromptOptimizeOutcome {
    if request.cancel.load(Ordering::SeqCst) {
        return PromptOptimizeOutcome::Cancelled;
    }
    let template = prompt_optimize::load_optimizer_template();
    let prompt = match prompt_optimize::build_prompt_with_context(
        &template,
        &request.target,
        &request.draft,
        &request.context,
    ) {
        Ok(prompt) => prompt,
        Err(error) => return PromptOptimizeOutcome::Failed(user_error(error)),
    };
    let run_request = crate::client::RunPrompt {
        prompt,
        workspace: Some("general".into()),
        session: None,
        harness: Some(request.config.harness.clone()),
        model: Some(request.config.model.clone()),
        variant: request.config.variant.clone(),
        agent: None,
        background: true,
        idempotency: Some(format!(
            "warp-agent-optimize-{}-{}",
            std::process::id(),
            request.token
        )),
        attachments: Vec::new(),
        command: None,
        skill: None,
    };
    let reply = client.run_prompt(run_request).recv_blocking();
    let value = match reply {
        Ok(value) => value,
        Err(_) => {
            return PromptOptimizeOutcome::Failed(
                "Warp Agent could not start the prompt optimization.".into(),
            );
        }
    };
    let Some(run_id) = value
        .get("run")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .filter(|run| !run.is_empty())
    else {
        return PromptOptimizeOutcome::Failed(
            "Warp Agent did not return a prompt optimization run.".into(),
        );
    };

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if request.cancel.load(Ordering::SeqCst) {
            cancel(client, &run_id);
            return PromptOptimizeOutcome::Cancelled;
        }
        if Instant::now() >= deadline {
            cancel(client, &run_id);
            return PromptOptimizeOutcome::Failed("The prompt optimization timed out.".into());
        }
        let snapshot = match client.run(&run_id).recv_blocking() {
            Ok(snapshot) => snapshot,
            Err(_) => {
                return PromptOptimizeOutcome::Failed(
                    "Lost the connection to Warp Agent while optimizing the prompt.".into(),
                );
            }
        };
        match snapshot.get("state").and_then(serde_json::Value::as_str) {
            Some("completed") => {
                let text = snapshot
                    .get("result")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                return match prompt_optimize::extract_prompt(text) {
                    Some(text) => PromptOptimizeOutcome::Done(text),
                    None => PromptOptimizeOutcome::Failed(
                        "The optimizer returned an empty prompt.".into(),
                    ),
                };
            }
            Some("failed") | Some("interrupted") => {
                return PromptOptimizeOutcome::Failed(
                    "The prompt optimization did not complete.".into(),
                );
            }
            Some("cancelled") => return PromptOptimizeOutcome::Cancelled,
            Some("waiting") => {
                cancel(client, &run_id);
                return PromptOptimizeOutcome::Failed(
                    "Agent needed a response; prompt optimization was cancelled.".into(),
                );
            }
            Some("queued" | "running") => {
                std::thread::sleep(POLL);
            }
            _ => {
                return PromptOptimizeOutcome::Failed(
                    "Warp Agent returned an unknown prompt optimization state.".into(),
                );
            }
        }
    }
}

fn cancel(client: &crate::client::ClientSender, run: &str) {
    let _ = client.cancel(run).recv_blocking();
}

fn user_error(error: PromptOptimizeError) -> String {
    error.to_string()
}
