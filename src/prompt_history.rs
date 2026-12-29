//! Composer ↑ prompt history on disk: an append-only JSONL log at
//! `~/.warp/agent/prompt_history.jsonl` (one JSON string per line). A send
//! appends one line and never rewrites `ui.json`; the file is rewritten
//! atomically only when a cap is exceeded or duplicates/oversize/corrupt lines
//! need cleanup. The newest prompt is the last entry.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::Path;

use warpui_kit_platform::io::write_atomically;

/// The most prompts the composer's ↑ history keeps, in memory and on disk.
pub const PROMPT_HISTORY_CAP: usize = 100;
/// Longest prompt (in characters) kept by the history; longer entries are
/// skipped entirely, never truncated.
pub const PROMPT_HISTORY_ENTRY_MAX_CHARS: usize = 8192;
/// Most characters across all kept prompts; oldest entries are dropped first.
pub const PROMPT_HISTORY_TOTAL_MAX_CHARS: usize = 131072;

/// Whether `text` is within the per-entry length limit.
pub fn entry_fits(text: &str) -> bool {
    text.chars().count() <= PROMPT_HISTORY_ENTRY_MAX_CHARS
}

/// Applies the history's limits to an oldest-first list: drops blank or
/// over-length entries, collapses exact repeats to their newest position, caps
/// the count at [`PROMPT_HISTORY_CAP`] and the total length at
/// [`PROMPT_HISTORY_TOTAL_MAX_CHARS`] by dropping the oldest entries.
pub fn bounded(entries: impl IntoIterator<Item = String>) -> Vec<String> {
    let entries: Vec<String> = entries.into_iter().collect();
    let mut seen = HashSet::new();
    let mut kept: Vec<String> = entries
        .into_iter()
        .rev()
        .filter(|entry| !entry.trim().is_empty() && entry_fits(entry))
        .filter(|entry| seen.insert(entry.clone()))
        .collect();
    kept.reverse();

    if kept.len() > PROMPT_HISTORY_CAP {
        kept.drain(..kept.len() - PROMPT_HISTORY_CAP);
    }

    let mut total = 0usize;
    let mut start = kept.len();
    while start > 0 {
        let chars = kept[start - 1].chars().count();
        if total + chars > PROMPT_HISTORY_TOTAL_MAX_CHARS {
            break;
        }
        total += chars;
        start -= 1;
    }
    if start > 0 {
        kept.drain(..start);
    }
    kept
}

fn char_sum(entries: &[String]) -> usize {
    entries.iter().map(|entry| entry.chars().count()).sum()
}

/// Serializes entries as one JSON string per line.
fn jsonl_text(entries: &[String]) -> String {
    let mut text = String::new();
    for entry in entries {
        if let Ok(line) = serde_json::to_string(entry) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    text
}

/// Atomically rewrites the whole log to `entries`.
pub fn compact(path: &Path, entries: &[String]) -> io::Result<()> {
    write_atomically(path, &jsonl_text(entries)).map_err(|err| io::Error::other(format!("{err:#}")))
}

/// Appends one JSON string line to the log, creating it and its parent folder
/// when absent.
fn append_line(path: &Path, entry: &str) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = format!(
        "{}\n",
        serde_json::to_string(entry).map_err(io::Error::other)?
    );
    file.write_all(line.as_bytes())?;
    file.sync_data()
}

/// Whether the log currently holds at least one valid JSON string entry.
pub fn has_entries(path: &Path) -> bool {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .any(|line| !line.trim().is_empty() && serde_json::from_str::<String>(line).is_ok()),
        Err(_) => false,
    }
}

/// Seeds an absent or empty log from legacy `ui.json` entries (already bounded
/// to the limits). Called before the legacy key is removed from `ui.json`, so
/// a crash in between never duplicates entries on the next load.
pub fn seed_from_legacy(path: &Path, legacy: Vec<String>) {
    if has_entries(path) {
        return;
    }
    let seeded = bounded(legacy);
    if seeded.is_empty() {
        return;
    }
    if let Err(err) = compact(path, &seeded) {
        tracing::warn!(
            "could not migrate prompt history to {}: {err}",
            path.display()
        );
    }
}

/// Reads the log and bounds it for recall. A missing file reads as empty
/// without being created; a file with over-cap, duplicate, over-length or
/// unparseable lines is compacted once to match the bounded list.
pub fn load(path: &Path) -> Vec<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!("could not read prompt history {}: {err}", path.display());
            return Vec::new();
        }
    };
    let mut parsed = Vec::new();
    let mut dirty = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            dirty = true;
            continue;
        }
        match serde_json::from_str::<String>(line) {
            Ok(entry) => parsed.push(entry),
            Err(_) => dirty = true,
        }
    }
    let bounded = bounded(parsed.clone());
    if (dirty || bounded != parsed)
        && let Err(err) = compact(path, &bounded)
    {
        tracing::warn!("could not compact prompt history {}: {err}", path.display());
    }
    bounded
}

/// Records one sent prompt in memory and on disk. Returns `false` without
/// recording anything when `text` is blank or exceeds
/// [`PROMPT_HISTORY_ENTRY_MAX_CHARS`]. Ordinary sends append one JSONL line;
/// a send that repeats an earlier prompt or exceeds a cap compacts the log to
/// the in-memory list instead.
pub fn record(path: &Path, history: &mut Vec<String>, text: &str) -> bool {
    if text.trim().is_empty() || !entry_fits(text) {
        return false;
    }
    let before_chars = char_sum(history);
    let mut next = history.clone();
    next.retain(|prompt| prompt != text);
    next.push(text.to_string());
    let next = bounded(next);
    let appended_chars = text.chars().count();
    let clean_append =
        next.len() == history.len() + 1 && char_sum(&next) == before_chars + appended_chars;
    *history = next;

    let result = if clean_append {
        append_line(path, text).or_else(|err| {
            // Keep the durable log consistent with recall if the append failed.
            compact(path, history).map_err(|compact_err| {
                io::Error::other(format!("{err}; compact fallback failed: {compact_err}"))
            })
        })
    } else {
        compact(path, history)
    };
    if let Err(err) = result {
        tracing::warn!("could not persist prompt history {}: {err}", path.display());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_drops_oversize_dedupes_and_caps_count_and_total() {
        let oversize = "x".repeat(PROMPT_HISTORY_ENTRY_MAX_CHARS + 1);
        let exact = "x".repeat(PROMPT_HISTORY_ENTRY_MAX_CHARS);
        let entries = vec![
            "first".to_string(),
            oversize,
            "second".to_string(),
            "first".to_string(),
            "   ".to_string(),
            exact.clone(),
        ];
        let out = bounded(entries);
        assert_eq!(out, vec!["second".to_string(), "first".to_string(), exact]);

        let many: Vec<String> = (0..(PROMPT_HISTORY_CAP + 20))
            .map(|i| format!("p-{i}"))
            .collect();
        let capped = bounded(many);
        assert_eq!(capped.len(), PROMPT_HISTORY_CAP);
        assert_eq!(capped.first().map(String::as_str), Some("p-20"));
        let newest = format!("p-{}", PROMPT_HISTORY_CAP + 19);
        assert_eq!(capped.last().map(String::as_str), Some(newest.as_str()));

        // 17 unique entries of exactly 8192 chars exceed 131072 total chars by
        // one entry, so the oldest one drops and 16 remain.
        let heavy: Vec<String> = (0..17)
            .map(|i| format!("{i:04}{}", "y".repeat(PROMPT_HISTORY_ENTRY_MAX_CHARS - 4)))
            .collect();
        let heavy_bounded = bounded(heavy);
        assert_eq!(heavy_bounded.len(), 16);
        assert_eq!(char_sum(&heavy_bounded), PROMPT_HISTORY_TOTAL_MAX_CHARS);
        let newest = format!("0016{}", "y".repeat(PROMPT_HISTORY_ENTRY_MAX_CHARS - 4));
        assert_eq!(
            heavy_bounded.last().map(String::as_str),
            Some(newest.as_str())
        );
    }
}
