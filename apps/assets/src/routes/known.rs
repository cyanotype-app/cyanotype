//! `POST /assets/check/known`: the browser's cheap pre-check (docs/import.md, "Skipping files that are already there").
//!
//! The body is `{"files": [{"filename", "size_bytes", "file_modified_at"}, ...]` (at most [`MAX_FILES`]) and the answer has one
//! entry per file, in the same order: `{"known": true, "asset_id"}` or `{"known": false}`.
//!
//! A file is **known** only when the caller's library holds exactly one asset with exactly that triple and that asset is live:
//!
//! - `filename`: byte-for-byte equal to the stored `original_name` (what the upload's check call sent). No case folding and no Unicode
//!   normalisation: a name that differs in case or in NFC/NFD form is simply not known and goes through the full read and hash,
//!   which is the safe direction. Names over [`MAX_NAME_BYTES`] (or holding a NUL, which Postgres text cannot) are never known.
//! - `size_bytes`: equal to the stored size.
//! - `file_modified_at`: equal to the stored `file_modified_at` as stored (microseconds). Browsers send whole milliseconds, some
//!   filesystems have 1 s or 2 s resolution; the comparison is exact either way and never rounds. A time with a sub-microsecond part
//!   (which the column cannot hold) is never known, and an asset stored without a modified time never matches.
//! - Ambiguous triples are not known: when more than one asset of the caller (live or in the trash) has the triple, the triple does
//!   not identify content, so the full hash decides. The same goes for a triple held only by an asset in the trash: `/assets/check`
//!   would start an upload that revives it, so the client must go on to it.
//!
//! Everything else mirrors `/assets/check` for a hash match: hidden, archived, stack members and the hidden RAW of a pair are in the
//! library, so they are known. Only the caller's own library is searched, with the same key scope (`ImportUser`) as `/assets/check`.
use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use cyanotype_service::{ApiError, ApiResult, ImportUser};

/// Files per request: a few hundred keeps the request small and the one query cheap.
pub(super) const MAX_FILES: usize = 200;
/// Longest name that can be known. Real file names are at most 255 bytes; the cap bounds the request body.
const MAX_NAME_BYTES: usize = 1024;
/// Request body limit: `MAX_FILES` names at the cap plus the JSON around them.
pub(super) const BODY_LIMIT: usize = 512 * 1024;

/// The batch lookup: $1 owner, $2..$5 the entries as parallel arrays (position, name, size, modified time).
pub(super) const LOOKUP_SQL: &str = "SELECT t.i, count(*), (array_agg(a.id) FILTER (WHERE a.deleted_at IS NULL))[1]
     FROM unnest($2::int4[], $3::text[], $4::int8[], $5::timestamptz[]) AS t(i, name, size, mtime)
     JOIN assets a ON a.owner_id = $1 AND a.size_bytes = t.size AND a.file_modified_at = t.mtime AND a.original_name = t.name
     GROUP BY t.i";

#[derive(Deserialize)]
pub(super) struct KnownRequest {
    files: Vec<KnownFile>,
}

#[derive(Deserialize)]
struct KnownFile {
    filename: String,
    size_bytes: i64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    file_modified_at: Option<OffsetDateTime>,
}

#[derive(Serialize, PartialEq, Debug)]
pub(super) struct KnownEntry {
    known: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<Uuid>,
}

#[derive(Serialize)]
pub(super) struct KnownResponse {
    files: Vec<KnownEntry>,
}

pub(super) async fn known(
    State(s): State<AppState>,
    user: ImportUser,
    Json(req): Json<KnownRequest>,
) -> ApiResult<Json<KnownResponse>> {
    if req.files.len() > MAX_FILES {
        return Err(ApiError::BadRequest(format!("at most {MAX_FILES} files per request")));
    }
    // Entries that cannot match are answered "not known" without a lookup (and without failing the batch).
    let (mut names, mut sizes, mut times, mut at) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, f) in req.files.iter().enumerate() {
        let Some(t) = f.file_modified_at else { continue };
        if f.size_bytes <= 0
            || f.filename.is_empty()
            || f.filename.len() > MAX_NAME_BYTES
            || f.filename.contains('\0')
            || t.nanosecond() % 1000 != 0
        {
            continue;
        }
        names.push(f.filename.clone());
        sizes.push(f.size_bytes);
        times.push(t);
        at.push(i as i32);
    }
    let mut out: Vec<KnownEntry> = req
        .files
        .iter()
        .map(|_| KnownEntry {
            known: false,
            asset_id: None,
        })
        .collect();
    if !at.is_empty() {
        // One indexed pass (assets_known_idx on owner, size, mtime; the name is filtered on the few rows that remain). Rows of the
        // trash are counted so that a live twin of a trashed asset is ambiguous, but a lone trashed one is not known.
        let rows: Vec<(i32, i64, Option<Uuid>)> = sqlx::query_as(LOOKUP_SQL)
            .bind(user.id)
            .bind(&at)
            .bind(&names)
            .bind(&sizes)
            .bind(&times)
            .fetch_all(&s.db)
            .await?;
        for (i, n, id) in rows {
            if n == 1 && id.is_some() {
                out[i as usize] = KnownEntry {
                    known: true,
                    asset_id: id,
                };
            }
        }
    }
    Ok(Json(KnownResponse { files: out }))
}
