//! Shared current-schema, atomic, owner-only persistence primitives for the
//! runtime's settings, model cache, runtime state and run journal.
//!
//! A document is written through a temp file created owner-only before the
//! rename (no post-rename permission window on Unix). Current-schema documents
//! may carry unknown keys forward; a newer `schema_version` is never replaced.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use warpui_kit_platform::config::{CURRENT_VERSION, VERSION_KEY};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DocumentError {
    Missing,
    Unsupported(String),
    Newer { found: u64 },
    Corrupt(String),
    Io(String),
}

pub(super) fn existing_document(path: &Path) -> Option<Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

pub(super) fn ensure_not_newer(path: &Path, existing: &Option<Value>) -> Result<(), String> {
    if let Some(found) = existing
        .as_ref()
        .and_then(|value| value.get(VERSION_KEY))
        .and_then(Value::as_u64)
        && found > u64::from(CURRENT_VERSION)
    {
        return Err(format!(
            "{} was written by schema_version {found}, newer than {}; leaving it untouched",
            path.display(),
            CURRENT_VERSION
        ));
    }
    Ok(())
}

/// Carry the keys the current on-disk document holds but the typed value does
/// not (same rule as the kit store): objects merge key by key, scalars and
/// arrays are replaced by the live value, and the version key is never carried.
pub(super) fn merge_unknown(current: &Map<String, Value>, next: &mut Value) {
    let Some(next) = next.as_object_mut() else {
        return;
    };
    for (key, old) in current {
        if key == VERSION_KEY {
            continue;
        }
        let child = next.entry(key.clone()).or_insert_with(|| old.clone());
        if child.is_object()
            && let Some(old) = old.as_object()
        {
            merge_unknown(old, child);
        }
    }
}

/// Atomic replacement whose temp file is created with owner-only mode before
/// the rename, so the target is never world/group readable on Unix even
/// briefly.
pub(super) fn write_private_bytes_atomically(path: &Path, contents: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(
        "{file_name}.{nanos:x}-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let written = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "{} could not be saved atomically: {error}",
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn write_private_atomically(path: &Path, contents: &str) -> Result<(), String> {
    write_private_bytes_atomically(path, contents.as_bytes())
}

/// Serialize one versioned document through [`write_private_atomically`].
/// Current-schema unknown keys are carried when `preserve_unknown` is set;
/// a newer document is refused and left untouched.
pub(super) fn write_versioned_json(
    path: &Path,
    mut value: Value,
    preserve_unknown: bool,
    label: &str,
) -> Result<(), String> {
    let existing = existing_document(path);
    ensure_not_newer(path, &existing)?;
    if preserve_unknown
        && let Some(current) = existing.as_ref().and_then(Value::as_object)
        && current.get(VERSION_KEY).and_then(Value::as_u64) == Some(u64::from(CURRENT_VERSION))
    {
        merge_unknown(current, &mut value);
    }
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("{label} did not serialize as an object"))?;
    object.insert(VERSION_KEY.to_string(), Value::from(CURRENT_VERSION));
    let text = serde_json::to_string_pretty(&value)
        .map_err(|error| format!("{label} could not be serialized: {error}"))?;
    write_private_atomically(path, &text).map_err(|error| format!("{label} {error}"))
}

/// Load an existing document only when it is a current-schema JSON object.
/// Anything else is a refusal: normal journal writes never replace a corrupt,
/// unsupported, unversioned or newer file (settings/cache explicit saves use
/// the permissive writer above instead).
fn current_document(path: &Path, label: &str) -> Result<Option<Value>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "{label} {} could not be read ({error}); leaving it untouched",
                path.display()
            ));
        }
    };
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        format!(
            "{label} {} is corrupt ({error}); refusing to replace it",
            path.display()
        )
    })?;
    let Some(object) = value.as_object() else {
        return Err(format!(
            "{label} {} is an unsupported non-object document; refusing to replace it",
            path.display()
        ));
    };
    let found = match object.get(VERSION_KEY) {
        Some(version) => version.as_u64().ok_or_else(|| {
            format!(
                "{label} {} has an unsupported schema_version; refusing to replace it",
                path.display()
            )
        })?,
        None => {
            return Err(format!(
                "{label} {} is unsupported (no schema_version); refusing to replace it",
                path.display()
            ));
        }
    };
    if found == 0 {
        return Err(format!(
            "{label} {} is unsupported (schema_version 0); refusing to replace it",
            path.display()
        ));
    }
    if found > u64::from(CURRENT_VERSION) {
        return Err(format!(
            "{label} {} is newer (schema_version {found}, this build writes {}); refusing to replace it",
            path.display(),
            CURRENT_VERSION
        ));
    }
    if found < u64::from(CURRENT_VERSION) {
        return Err(format!(
            "{label} {} is unsupported (schema_version {found}, this build writes {}); refusing to replace it",
            path.display(),
            CURRENT_VERSION
        ));
    }
    Ok(Some(value))
}

/// Strict writer with the two knobs the run journal needs: `compact` writes
/// one line instead of the large pretty document, and `drop_existing_keys`
/// removes retired derived keys from the on-disk document before unknown-key
/// preservation merges it back, so legacy fields disappear on the first save
/// while an older build's genuine unknown keys still survive.
pub(super) fn write_current_versioned_json_with_options(
    path: &Path,
    mut value: Value,
    preserve_unknown: bool,
    drop_existing_keys: &[&str],
    compact: bool,
    label: &str,
) -> Result<(), String> {
    let mut existing = current_document(path, label)?;
    if let Some(current) = existing.as_mut().and_then(Value::as_object_mut) {
        for key in drop_existing_keys {
            current.remove(*key);
        }
    }
    if preserve_unknown && let Some(current) = existing.as_ref().and_then(Value::as_object) {
        merge_unknown(current, &mut value);
    }
    let object = value
        .as_object_mut()
        .ok_or_else(|| format!("{label} did not serialize as an object"))?;
    object.insert(VERSION_KEY.to_string(), Value::from(CURRENT_VERSION));
    let text = if compact {
        serde_json::to_string(&value)
            .map_err(|error| format!("{label} could not be serialized: {error}"))?
    } else {
        serde_json::to_string_pretty(&value)
            .map_err(|error| format!("{label} could not be serialized: {error}"))?
    };
    write_private_atomically(path, &text).map_err(|error| format!("{label} {error}"))
}

/// Read a current-schema versioned JSON document. Missing, unsupported,
/// newer and corrupt documents are distinguished so callers can leave them
/// untouched and report them in diagnostics.
pub(super) fn read_versioned_json<T: DeserializeOwned>(path: &Path) -> Result<T, DocumentError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(DocumentError::Missing);
        }
        Err(error) => return Err(DocumentError::Io(error.to_string())),
    };
    let mut value: Value =
        serde_json::from_str(&text).map_err(|error| DocumentError::Corrupt(error.to_string()))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| DocumentError::Unsupported("document is not a JSON object".into()))?;
    let found = match object.remove(VERSION_KEY) {
        Some(version) => version.as_u64().ok_or_else(|| {
            DocumentError::Unsupported("schema_version is not an unsigned integer".into())
        })?,
        None => {
            return Err(DocumentError::Unsupported(
                "document has no schema_version".into(),
            ));
        }
    };
    if found == 0 {
        return Err(DocumentError::Unsupported(
            "document has schema_version 0".into(),
        ));
    }
    if found > u64::from(CURRENT_VERSION) {
        return Err(DocumentError::Newer { found });
    }
    if found < u64::from(CURRENT_VERSION) {
        return Err(DocumentError::Unsupported(format!(
            "schema_version {found} is older than {}",
            CURRENT_VERSION
        )));
    }
    serde_json::from_value(value).map_err(|error| DocumentError::Corrupt(error.to_string()))
}
