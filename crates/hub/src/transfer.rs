//! Export and import of the object files as a zip. An import writes
//! nothing itself: it gives file changes for `config/preview` and
//! `config/apply`, so it is checked, shown and written like any edit.

use crate::Hub;
use crate::api::ApiError;
use crate::auth::CurrentUser;
use crate::config::{admin, blocking, files, writable};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::sync::Arc;
use std::time::SystemTime;
use tracing::info;
use watcher_config::edit::{self, EditError};
use watcher_config::files::{self, Change, File};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

/// The most bytes a zip may have, and its files unpacked: far above real
/// configurations, but a small zip can't fill the memory.
pub const MAX_SIZE: usize = 64 * 1024 * 1024;

type Shared = State<Arc<Hub>>;
type User = Option<Extension<CurrentUser>>;

#[derive(Deserialize)]
pub struct ExportQuery {
    /// Turn off all notify rules in the copy.
    #[serde(default)]
    muted: bool,
}

/// The object files as a zip, as they are on disk.
pub async fn export(
    State(hub): Shared,
    user: User,
    Query(q): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let by = admin(&hub, &user)?;
    let dir = files(&hub)?.dir.clone();
    let zip = blocking(move || {
        let list = files::list(&dir)
            .map_err(|e| ApiError::Internal(format!("cannot read the object files: {e}")))?;
        pack(list, q.muted)
    })
    .await??;
    let muted = if q.muted { "-muted" } else { "" };
    info!(
        "config downloaded by {by}{}",
        if q.muted { " (muted)" } else { "" }
    );
    let now = watcher_core::time::rfc3339_seconds(SystemTime::now()).to_string();
    let date = now.split('T').next().unwrap_or_default();
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"watcher-config-{date}{muted}.zip\""),
            ),
            // Contacts can hold tokens.
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        zip,
    )
        .into_response())
}

fn pack(list: Vec<File>, muted: bool) -> Result<Vec<u8>, ApiError> {
    let failed = |e: String| ApiError::Internal(format!("cannot create the zip: {e}"));
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for file in list {
        // A file that can't be read can't be muted either: no copy is
        // better than one that still notifies.
        let text = if muted {
            edit::mute(&file.text).map_err(|e| {
                let message = match e {
                    EditError::Parse { message, .. } => message,
                    other => other.to_string(),
                };
                ApiError::BadRequest(format!("{}: {message}", file.path))
            })?
        } else {
            file.text
        };
        // The files can hold tokens, so unpacking keeps them private.
        zip.start_file(
            &*file.path,
            SimpleFileOptions::default().unix_permissions(0o600),
        )
        .map_err(|e| failed(e.to_string()))?;
        zip.write_all(text.as_bytes())
            .map_err(|e| failed(e.to_string()))?;
    }
    Ok(zip
        .finish()
        .map_err(|e| failed(e.to_string()))?
        .into_inner())
}

#[derive(Deserialize)]
pub struct ImportQuery {
    /// Delete the files that aren't in the zip.
    #[serde(default)]
    replace: bool,
}

/// The changes that bring the object files to what is in the zip. Writes
/// nothing: preview or apply them.
pub async fn import(
    State(hub): Shared,
    user: User,
    Query(q): Query<ImportQuery>,
    body: Bytes,
) -> Result<Response, ApiError> {
    admin(&hub, &user)?;
    let files = files(&hub)?;
    writable(files)?;
    let dir = files.dir.clone();
    let (changes, skipped) = blocking(move || {
        let (new, skipped) = unpack(&body)?;
        let current = files::list(&dir)
            .map_err(|e| ApiError::Internal(format!("cannot read the object files: {e}")))?;
        Ok::<_, ApiError>((changes(current, new, q.replace), skipped))
    })
    .await??;
    Ok(Json(json!({ "changes": changes, "skipped": skipped })).into_response())
}

/// The object files in a zip by path, and the names of its other files.
fn unpack(bytes: &[u8]) -> Result<(BTreeMap<String, String>, Vec<String>), ApiError> {
    let bad = |e: String| ApiError::BadRequest(e);
    let mut zip =
        ZipArchive::new(Cursor::new(bytes)).map_err(|e| bad(format!("not a zip file: {e}")))?;
    let mut found = BTreeMap::new();
    let mut skipped = Vec::new();
    let mut left = MAX_SIZE as u64;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).map_err(|e| bad(format!("zip: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| bad(format!("zip: {e}")))?
            .into_owned();
        // Also refuses paths that would leave the object directory.
        if files::resolve(std::path::Path::new(""), &name).is_err() {
            skipped.push(name);
            continue;
        }
        // Counted while reading: the size in the zip can be a lie.
        let mut data = Vec::new();
        entry
            .take(left + 1)
            .read_to_end(&mut data)
            .map_err(|e| bad(format!("{name}: {e}")))?;
        left = left
            .checked_sub(data.len() as u64)
            .ok_or_else(|| bad(format!("the files are over {} MiB", MAX_SIZE >> 20)))?;
        let text = String::from_utf8(data).map_err(|_| bad(format!("{name}: not UTF-8 text")))?;
        found.insert(name, text);
    }
    if found.is_empty() {
        return Err(bad("the zip has no .toml files".into()));
    }
    Ok((found, skipped))
}

/// Only what differs, so an import of the same files changes nothing.
fn changes(current: Vec<File>, mut new: BTreeMap<String, String>, replace: bool) -> Vec<Change> {
    let mut out = Vec::new();
    for file in current {
        let text = new.remove(&file.path);
        if text.as_ref() == Some(&file.text) || (text.is_none() && !replace) {
            continue;
        }
        out.push(Change {
            path: file.path,
            base: Some(file.hash),
            text,
        });
    }
    out.extend(new.into_iter().map(|(path, text)| Change {
        path,
        base: None,
        text: Some(text),
    }));
    out
}
