//! Dedicated journal writer thread.
//!
//! Every durable runtime transition is prepared as a staged state change and
//! handed to this actor as one batch. The actor writes the batch's run files
//! first and the workspace/session document last, in a single ordered queue, and restores
//! any files already replaced when a later write in the batch fails. Async
//! callers await completion before applying state/fan-out, so the service
//! never holds its state mutex across blocking file I/O and no event, wakeup
//! or in-memory durable transition becomes visible before the batch is
//! durable.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use tokio::sync::oneshot;

use super::persistence::write_private_bytes_atomically;
use super::runs::{RunId, RunRecord};
use super::settings::RuntimePaths;
use super::state::{
    JournalFaults, RuntimeDiagnosticKind, RuntimeStateFile, save_run_file, save_runtime_state,
};

#[derive(Clone, Debug)]
pub(super) struct JournalError {
    pub path: PathBuf,
    pub kind: RuntimeDiagnosticKind,
    pub message: String,
}

impl JournalError {
    pub(super) fn service_message(&self) -> String {
        format!("journal: {}", self.message)
    }
}

/// One ordered persistence batch. `changed_runs` names the runs whose runtime
/// index membership/state/cancel fields changed, so index-only faults can be
/// targeted without being consumed by run-file progress writes.
#[derive(Default)]
pub(super) struct JournalBatch {
    pub run_records: Vec<RunRecord>,
    pub runtime_state: Option<RuntimeStateFile>,
    pub changed_runs: Vec<RunId>,
}

impl JournalBatch {
    pub(super) fn is_empty(&self) -> bool {
        self.run_records.is_empty() && self.runtime_state.is_none()
    }
}

struct JournalRequest {
    batch: JournalBatch,
    reply: oneshot::Sender<Result<(), JournalError>>,
}

#[derive(Clone)]
pub(super) struct JournalWriter {
    sender: Sender<JournalRequest>,
    fallback_path: PathBuf,
}

impl JournalWriter {
    pub(super) fn start(paths: RuntimePaths, faults: JournalFaults) -> Self {
        let (sender, receiver) = mpsc::channel::<JournalRequest>();
        let writer_paths = paths.clone();
        let writer_faults = faults.clone();
        let fallback_path = paths.runtime_state_file.clone();
        let spawn_result = std::thread::Builder::new()
            .name("warp-agent-journal".into())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    let result = execute_batch(&writer_paths, &writer_faults, &request.batch);
                    let _ = request.reply.send(result);
                }
            });
        if let Err(error) = spawn_result {
            tracing::error!("runtime journal writer thread could not start: {error}");
        }
        Self {
            sender,
            fallback_path,
        }
    }

    pub(super) async fn write(&self, batch: JournalBatch) -> Result<(), JournalError> {
        if batch.is_empty() {
            return Ok(());
        }
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(JournalRequest { batch, reply })
            .map_err(|_| JournalError {
                path: self.fallback_path.clone(),
                kind: RuntimeDiagnosticKind::Io,
                message: "journal writer thread is not running".into(),
            })?;
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(JournalError {
                path: self.fallback_path.clone(),
                kind: RuntimeDiagnosticKind::Io,
                message: "journal writer dropped before replying".into(),
            }),
        }
    }
}

fn run_file_path(paths: &RuntimePaths, run: &RunId) -> PathBuf {
    paths.runs_dir.join(format!("{}.json", run.as_str()))
}

fn classify(message: &str) -> RuntimeDiagnosticKind {
    let lower = message.to_ascii_lowercase();
    if lower.contains("newer") {
        RuntimeDiagnosticKind::Newer
    } else if lower.contains("unsupported") {
        RuntimeDiagnosticKind::Unsupported
    } else if lower.contains("corrupt") {
        RuntimeDiagnosticKind::Corrupt
    } else {
        RuntimeDiagnosticKind::Io
    }
}

fn snapshot_file(path: &Path) -> Result<Option<Vec<u8>>, JournalError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(JournalError {
            path: path.to_path_buf(),
            kind: RuntimeDiagnosticKind::Io,
            message: format!(
                "{} could not be read before writing ({error})",
                path.display()
            ),
        }),
    }
}

fn restore_file(path: &Path, previous: &Option<Vec<u8>>) {
    match previous {
        Some(bytes) => {
            if let Err(error) = write_private_bytes_atomically(path, bytes) {
                tracing::warn!(
                    "journal rollback could not restore {}: {error}",
                    path.display()
                );
            }
        }
        None => {
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    "journal rollback could not remove {}: {error}",
                    path.display()
                );
            }
        }
    }
}

fn execute_batch(
    paths: &RuntimePaths,
    faults: &JournalFaults,
    batch: &JournalBatch,
) -> Result<(), JournalError> {
    if !batch.run_records.is_empty() {
        faults.wait_run_write_block(&batch.run_records);
        if let Err(message) = faults.check_run_batch(&batch.run_records) {
            let path = batch
                .run_records
                .first()
                .map(|record| run_file_path(paths, &record.id))
                .unwrap_or_else(|| paths.runtime_state_file.clone());
            return Err(JournalError {
                path,
                kind: RuntimeDiagnosticKind::Io,
                message,
            });
        }
    }

    let mut snapshots: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for record in &batch.run_records {
        let path = run_file_path(paths, &record.id);
        let previous = snapshot_file(&path)?;
        snapshots.push((path, previous));
    }
    if batch.runtime_state.is_some() {
        let previous = snapshot_file(&paths.runtime_state_file)?;
        snapshots.push((paths.runtime_state_file.clone(), previous));
    }

    let mut written: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    let rollback = |written: &[(PathBuf, Option<Vec<u8>>)]| {
        for (path, previous) in written.iter().rev() {
            restore_file(path, previous);
        }
    };

    for record in &batch.run_records {
        let path = run_file_path(paths, &record.id);
        if let Err(message) = save_run_file(paths, record) {
            rollback(&written);
            return Err(JournalError {
                path,
                kind: classify(&message),
                message,
            });
        }
        let previous = snapshots
            .iter()
            .find(|(snapshot, _)| snapshot == &path)
            .and_then(|(_, previous)| previous.clone());
        written.push((path, previous));
    }

    if let Some(state) = &batch.runtime_state {
        if let Err(message) = faults.check_runtime_state_batch(&batch.changed_runs) {
            rollback(&written);
            return Err(JournalError {
                path: paths.runtime_state_file.clone(),
                kind: RuntimeDiagnosticKind::Io,
                message,
            });
        }
        if let Err(message) = save_runtime_state(paths, state) {
            rollback(&written);
            return Err(JournalError {
                path: paths.runtime_state_file.clone(),
                kind: classify(&message),
                message,
            });
        }
        let previous = snapshots
            .iter()
            .find(|(snapshot, _)| snapshot == &paths.runtime_state_file)
            .and_then(|(_, previous)| previous.clone());
        written.push((paths.runtime_state_file.clone(), previous));
    }

    Ok(())
}
