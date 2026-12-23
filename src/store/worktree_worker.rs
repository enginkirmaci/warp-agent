//! GUI-owned worktree worker.
//!
//! Repository probes and git worktree create/attach are process work. They run
//! on this store-owned OS thread, never on the GPUI thread and never through
//! the agent runtime: the CLI runtime owns sessions, turns and harness
//! children, while the worktree of a GUI draft is the app's own decision.
//! Results come back on the store's runtime outcome lane, drained by the
//! foreground pump and the 1 Hz tick.

use super::RuntimeOutcome;
use crate::oc::UiEvent;

/// One worktree job: probe a folder, create a draft's worktree, or re-attach
/// an existing branch at the same path.
pub(super) enum WorktreeCommand {
    Probe {
        folder: String,
    },
    Create {
        tile_key: String,
        repo: String,
        branch: String,
    },
    Attach {
        tile_key: String,
        repo: String,
        folder: String,
        branch: String,
    },
}

/// Spawn the worker thread and return the store's command sender. Dropping the
/// sender closes the lane and ends the thread after its current git call.
pub(super) fn spawn(
    outcomes: async_channel::Sender<RuntimeOutcome>,
) -> async_channel::Sender<WorktreeCommand> {
    let (tx, rx) = async_channel::unbounded::<WorktreeCommand>();
    let _ = std::thread::Builder::new()
        .name("worktree".into())
        .spawn(move || {
            while let Ok(command) = rx.recv_blocking() {
                let event = run(command);
                if outcomes
                    .send_blocking(RuntimeOutcome::UiEvent(event))
                    .is_err()
                {
                    break;
                }
            }
        });
    tx
}

fn run(command: WorktreeCommand) -> UiEvent {
    match command {
        WorktreeCommand::Probe { folder } => {
            let path = std::path::Path::new(&folder);
            let mut repository = None;
            let mut branch = None;
            let mut worktrees = Vec::new();
            if warpui_kit_worktree::is_repository(path)
                && let Ok(entries) = warpui_kit_worktree::list(path)
            {
                // git lists the main checkout first, whichever folder the call
                // ran from
                if let Some(main) = entries.iter().find(|entry| entry.main) {
                    repository = Some(main.path.to_string_lossy().into_owned());
                    let in_linked_worktree = entries
                        .iter()
                        .any(|entry| !entry.main && path.starts_with(&entry.path));
                    if !in_linked_worktree {
                        branch = main.branch.clone().filter(|branch| !branch.is_empty());
                    }
                }
                worktrees = entries
                    .into_iter()
                    .filter(|entry| !entry.main)
                    .map(|entry| (entry.path.to_string_lossy().into_owned(), entry.label()))
                    .collect();
            }
            UiEvent::RepositoryProbed {
                folder,
                repository,
                branch,
                worktrees,
            }
        }
        WorktreeCommand::Create {
            tile_key,
            repo,
            branch,
        } => match warpui_kit_worktree::create(std::path::Path::new(&repo), &branch) {
            Ok(created) => UiEvent::WorktreeCreated {
                tile_key,
                folder: created.path.to_string_lossy().into_owned(),
                branch: created.branch.unwrap_or(branch),
            },
            Err(err) => UiEvent::WorktreeFailed {
                tile_key,
                error: format!("{err:#}"),
            },
        },
        WorktreeCommand::Attach {
            tile_key,
            repo,
            folder,
            branch,
        } => {
            let error = warpui_kit_worktree::attach(
                std::path::Path::new(&repo),
                &branch,
                std::path::Path::new(&folder),
            )
            .err()
            .map(|err| format!("{err:#}"));
            UiEvent::WorktreeAttached {
                tile_key,
                folder,
                branch,
                error,
            }
        }
    }
}
