//! `POST /assets/upload`: a whole photo in ONE request (docs/import.md, "One-request upload"). For clients that can only make
//! a plain HTTP call (Apple Shortcuts): the body is the file, the query holds `filename`, optionally `album` (a title) and
//! `modified_at`.
//!
//! The content hash names the stored object (`keys::original`) and is not known until the last byte has arrived, so the body is
//! spooled to a temporary file while it is hashed (memory stays at one read buffer, whatever the size). Only then does the
//! normal machinery run, as the `check` + parts + `complete` flow would: the dedupe lookup, the limits (on the bytes actually
//! received), a multipart upload and its `uploads` row (so anything left behind is swept like any unfinished upload), the parts
//! read back from the file, and `register_in`. A request that stops mid-body has only touched the temporary file, which is
//! removed; nothing reaches the bucket or the database before the whole body is in.
//!
//! The albums: a photo already in the library is added at once, to the visible photo of its pair. A new photo is *held* for the
//! album (`takeout_imports`, the Google Takeout mechanism) and added by the worker once its metadata job has run, because that
//! job may pair it with a RAW or JPEG and move album membership onto the primary; adding it before that would race the move.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{Json, extract::State, http::StatusCode};
use bytes::Bytes;
use cyanotype_core::{keys, limits, metrics, takeout};
use http_body_util::BodyExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use super::{PART_SIZE, PROXY_PARTS, Request, UploadRow};
use crate::AppState;
use cyanotype_service::{ApiError, ApiResult, ImportUser};

/// The largest body this endpoint takes. Cloudflare, in front of the gateway, refuses request bodies over 100 MB, so this
/// stays under that with room for the headers; bigger files use the multipart flow (CLI, web app).
pub(super) const MAX_BODY_BYTES: u64 = 90_000_000;
/// Bodies being received (and spooled) at once per process: bounds the disk this endpoint uses to this many times
/// [`MAX_BODY_BYTES`]. A request that finds them all busy waits [`SLOT_WAIT`], then is told to come back.
const CONCURRENT_UPLOADS: usize = 4;
static UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(CONCURRENT_UPLOADS);
const SLOT_WAIT: Duration = Duration::from_secs(30);
/// Longest silence in a body (a phone that lost its signal), and the longest the whole body may take (90 MB at about
/// 90 KiB/s): a stalled or crawling client cannot pin a slot.
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_TOTAL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// The longest `filename` (bytes); real file names are at most 255.
const MAX_NAME_BYTES: usize = 1024;
/// Spool files are `{prefix}{uuid}` in the temp directory.
const SPOOL_PREFIX: &str = "cyanotype-upload-";

#[derive(Deserialize)]
struct Params {
    filename: Option<String>,
    album: Option<String>,
    modified_at: Option<String>,
}

/// A temporary file that removes itself, however the request ends.
pub(super) struct Spool(pub(super) PathBuf);

impl Spool {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("{SPOOL_PREFIX}{}", Uuid::new_v4())))
    }

    #[cfg(test)]
    pub(super) fn new_for_test() -> Self {
        Self::new()
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Remove spool files a previous process left behind (it died mid-request). Called once at startup, before any request.
pub fn clear_spool() {
    let Ok(dir) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for e in dir.flatten() {
        if e.file_name().to_string_lossy().starts_with(SPOOL_PREFIX) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn too_large(received: Option<u64>) -> ApiError {
    metrics::global().count("uploads.refused", 1, &[("reason", "upload_too_large")]);
    ApiError::Limited {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        code: "upload_too_large",
        message: format!(
            "This endpoint takes files up to {} MB. Use the web app or the cyanotype CLI for bigger files.",
            MAX_BODY_BYTES / 1_000_000
        ),
        details: serde_json::json!({"max_bytes": MAX_BODY_BYTES, "size_bytes": received}),
        retry_after_secs: None,
    }
}

fn clean_filename(name: Option<String>) -> ApiResult<String> {
    let name = name.unwrap_or_default();
    if name.trim().is_empty() {
        return Err(ApiError::BadRequest("filename is required".into()));
    }
    if name.contains('\0') || name.len() > MAX_NAME_BYTES {
        return Err(ApiError::BadRequest(format!(
            "filename must be at most {MAX_NAME_BYTES} bytes and hold no NUL"
        )));
    }
    Ok(name)
}

/// A blank album means none (a shortcut with an empty variable); otherwise the title as the albums API cleans it.
fn clean_album(album: Option<String>) -> ApiResult<Option<String>> {
    let Some(album) = album.as_deref().map(str::trim).filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    if album.contains('\0') || album.chars().count() > takeout::MAX_ALBUM_CHARS {
        return Err(ApiError::BadRequest(format!(
            "album must be at most {} characters",
            takeout::MAX_ALBUM_CHARS
        )));
    }
    Ok(Some(album.to_string()))
}

/// What the request said, validated.
struct Wanted {
    filename: String,
    album: Option<String>,
    modified_at: Option<OffsetDateTime>,
    content_type: String,
    declared: Option<u64>,
}

fn parse(req: &Request) -> ApiResult<Wanted> {
    let params: Params = serde_urlencoded::from_str(req.uri().query().unwrap_or(""))
        .map_err(|_| ApiError::BadRequest("the query string is not valid".into()))?;
    let modified_at = params
        .modified_at
        .as_deref()
        .map(|v| {
            OffsetDateTime::parse(v, &time::format_description::well_known::Rfc3339)
                .map_err(|_| ApiError::BadRequest("modified_at must be an RFC 3339 time (percent-encode a +)".into()))
        })
        .transpose()?;
    let header = |name| req.headers().get(name).and_then(|v| v.to_str().ok());
    let declared = match header(axum::http::header::CONTENT_LENGTH) {
        None => None,
        Some(v) => Some(
            v.parse::<u64>()
                .map_err(|_| ApiError::BadRequest("Content-Length is not a number".into()))?,
        ),
    };
    Ok(Wanted {
        filename: clean_filename(params.filename)?,
        album: clean_album(params.album)?,
        modified_at,
        content_type: header(axum::http::header::CONTENT_TYPE)
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string(),
        declared,
    })
}

/// The limits for a file of `size` bytes, before its body is read (only possible when `Content-Length` says the size). The
/// content is not known yet, so this cannot see that the file is already in the library: such a file is refused here too when
/// the account is over a limit, which `check` would have answered `exists` first.
async fn precheck_limits(db: &sqlx::PgPool, owner: Uuid, size: i64) -> ApiResult<()> {
    let mut conn = db.acquire().await?;
    if let Some(refusal) = limits::check_new_upload(&mut conn, owner, &[0u8; 32], size, false).await? {
        metrics::global().count("uploads.refused", 1, &[("reason", super::refusal_reason(&refusal))]);
        return Err(super::limit_error(&refusal));
    }
    Ok(())
}

/// What was received: the spool file, its SHA-256 and its size.
struct Received {
    spool: Spool,
    sha: [u8; 32],
    size: u64,
}

fn spool_error(e: std::io::Error) -> ApiError {
    tracing::warn!(error = ?e, "could not spool an upload");
    ApiError::Unavailable("the server could not store the upload temporarily; try again".into())
}

/// Stream the body into a spool file, hashing as it goes. Never more than one frame is in memory.
async fn receive(req: Request, declared: Option<u64>) -> ApiResult<Received> {
    let spool = Spool::new();
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&spool.0)
        .await
        .map_err(spool_error)?;
    let mut out = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut body = req.into_body();
    let started = tokio::time::Instant::now();
    loop {
        let frame = tokio::time::timeout(BODY_IDLE_TIMEOUT, body.frame())
            .await
            .map_err(|_| ApiError::RequestTimeout("timed out waiting for the file".into()))?;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|_| ApiError::BadRequest("upload interrupted".into()))?;
        if let Some(data) = frame.data_ref() {
            size += data.len() as u64;
            if size > MAX_BODY_BYTES {
                return Err(too_large(None));
            }
            if declared.is_some_and(|d| size > d) {
                return Err(ApiError::BadRequest("body is longer than Content-Length".into()));
            }
            hash.update(data);
            out.write_all(data).await.map_err(spool_error)?;
        }
        if started.elapsed() > BODY_TOTAL_TIMEOUT {
            return Err(ApiError::RequestTimeout("the file took too long to arrive".into()));
        }
    }
    out.flush().await.map_err(spool_error)?;
    if declared.is_some_and(|d| size < d) {
        return Err(ApiError::BadRequest("body is shorter than Content-Length".into()));
    }
    if size == 0 {
        return Err(ApiError::BadRequest(
            "the body is empty: send the file as the request body".into(),
        ));
    }
    Ok(Received {
        spool,
        sha: hash.finalize().into(),
        size,
    })
}

/// Everything after the body: runs in its own task so a client that hangs up once it has sent everything does not leave a
/// half-finished upload behind.
struct Finish {
    s: AppState,
    owner: Uuid,
    got: Received,
    want: Wanted,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

struct Outcome {
    asset_id: Uuid,
    created: bool,
}

pub(super) async fn upload(
    State(s): State<AppState>,
    user: ImportUser,
    req: Request,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let want = parse(&req)?;
    if let Some(declared) = want.declared {
        if declared == 0 {
            return Err(ApiError::BadRequest(
                "the body is empty: send the file as the request body".into(),
            ));
        }
        if declared > MAX_BODY_BYTES {
            return Err(too_large(Some(declared)));
        }
        precheck_limits(&s.db, user.id, declared as i64).await?;
    }
    let slot = tokio::time::timeout(SLOT_WAIT, UPLOADS.acquire())
        .await
        .map_err(|_| ApiError::Unavailable("the server is busy receiving other uploads; try again shortly".into()))?
        .map_err(|e| ApiError::Internal(e.into()))?;
    let got = receive(req, want.declared).await?;
    let job = Finish {
        s,
        owner: user.id,
        got,
        want,
        _slot: slot,
    };
    let outcome = tokio::spawn(finish(job))
        .await
        .map_err(|e| ApiError::Internal(e.into()))??;
    let (status, word) = if outcome.created {
        (StatusCode::CREATED, "created")
    } else {
        (StatusCode::OK, "exists")
    };
    Ok((
        status,
        Json(serde_json::json!({"status": word, "asset_id": outcome.asset_id})),
    ))
}

/// The album of an asset that is in the library already: the title's ordinary album (made if absent), the photo added now.
async fn file_in_album(db: &sqlx::PgPool, owner: Uuid, asset: Uuid, title: &str) -> ApiResult<()> {
    // The visible photo: a RAW paired behind a JPEG is in albums as its primary.
    let target: Uuid = sqlx::query_scalar("SELECT COALESCE(primary_id, id) FROM assets WHERE id = $1")
        .bind(asset)
        .fetch_one(db)
        .await?;
    takeout::add_to_album(db, owner, target, title).await?;
    Ok(())
}

async fn live_asset(db: &sqlx::PgPool, owner: Uuid, sha: &[u8]) -> ApiResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM assets WHERE owner_id = $1 AND sha256 = $2 AND deleted_at IS NULL")
            .bind(owner)
            .bind(sha)
            .fetch_optional(db)
            .await?,
    )
}

async fn finish(job: Finish) -> ApiResult<Outcome> {
    let Finish {
        s, owner, got, want, ..
    } = &job;
    let sha = &got.sha[..];
    let size = got.size as i64;

    // The same dedupe as `check`: a live copy answers before any limit is looked at, and the album is still applied.
    if let Some(asset_id) = live_asset(&s.db, *owner, sha).await? {
        if let Some(title) = &want.album {
            file_in_album(&s.db, *owner, asset_id, title).await?;
        }
        return Ok(Outcome {
            asset_id,
            created: false,
        });
    }
    super::refuse_if_purging(s, *owner, sha).await?;
    let in_library: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM assets WHERE owner_id = $1 AND sha256 = $2)")
            .bind(owner)
            .bind(sha)
            .fetch_one(&s.db)
            .await?;

    // The limits, on the bytes that really arrived, under the account lock held until the `uploads` row exists.
    let key = keys::original(*owner, &got.sha, &keys::sanitize_ext(&want.filename));
    let mut tx = s.db.begin().await?;
    super::enforce_limits(&mut tx, *owner, sha, size).await?;
    let metadata = super::original_metadata(*owner, &want.filename, want.modified_at);
    let upload_id = s
        .storage
        .create_multipart(&key, &want.content_type, metadata)
        .await
        .map_err(storage_error)?;
    sqlx::query(
        "INSERT INTO uploads (upload_id, owner_id, sha256, key, size_bytes, part_size, original_name, content_type, file_modified_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(&upload_id)
    .bind(owner)
    .bind(sha)
    .bind(&key)
    .bind(size)
    .bind(PART_SIZE)
    .bind(&want.filename)
    .bind(&want.content_type)
    .bind(want.modified_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // From here the row exists: whatever fails, the multipart upload is aborted with it (or, should that fail too, swept by
    // the janitor like any unfinished upload).
    let stored = store(s, &key, &upload_id, &got.spool.0, size).await;
    if let Err(e) = stored {
        if let Err(abort) = crate::janitor::abort_upload(&s.db, &s.storage, &upload_id).await {
            tracing::warn!(error = ?abort, "could not abort a failed one-request upload; the janitor will");
        }
        return Err(e);
    }

    let up = UploadRow {
        sha256: sha.to_vec(),
        key,
        size_bytes: size,
        original_name: want.filename.clone(),
        content_type: want.content_type.clone(),
        file_modified_at: want.modified_at,
    };
    let registered = register(
        s,
        *owner,
        &upload_id,
        &up,
        want.album.as_deref().filter(|_| !in_library),
    )
    .await;
    let (asset_id, created) = match registered {
        Ok(r) => r,
        Err(e) => {
            // The object is stored under its content key; only the pending row is forgotten (never the object: a trashed
            // copy of the same content may be using it).
            let _ = sqlx::query("DELETE FROM uploads WHERE upload_id = $1")
                .bind(&upload_id)
                .execute(&s.db)
                .await;
            return Err(e);
        }
    };
    if created {
        let m = metrics::global();
        let tags = [("family", metrics::family(&up.content_type, &up.original_name))];
        m.count("uploads.completed", 1, &tags);
        m.count("uploads.bytes", up.size_bytes.max(0) as u64, &tags);
    }
    // A copy that was in the trash (or a lost race with the same file) is in the library now: its album is added here. A
    // brand-new photo's is held and added once it has been processed.
    if let Some(title) = &want.album
        && (in_library || !created)
    {
        file_in_album(&s.db, *owner, asset_id, title).await?;
    }
    Ok(Outcome { asset_id, created })
}

fn storage_error(e: anyhow::Error) -> ApiError {
    tracing::warn!(error = ?e, "storage failed an upload");
    ApiError::BadGateway("storage rejected the upload".into())
}

/// Send the spooled file to the bucket as the parts of the multipart upload, then complete it and check its size. Parts are
/// read one at a time, holding a proxy-part permit, so memory is bounded like the browser proxy's.
async fn store(s: &AppState, key: &str, upload_id: &str, path: &Path, size: i64) -> ApiResult<()> {
    let mut file = tokio::fs::File::open(path).await.map_err(spool_error)?;
    let n_parts = (size + PART_SIZE - 1) / PART_SIZE;
    let mut parts = Vec::with_capacity(n_parts as usize);
    for number in 1..=n_parts as i32 {
        let _permit = PROXY_PARTS.acquire().await.map_err(|e| ApiError::Internal(e.into()))?;
        let mut buf = vec![0u8; super::expected_part_size(number, size, PART_SIZE) as usize];
        file.read_exact(&mut buf).await.map_err(spool_error)?;
        let etag = s
            .storage
            .upload_part(key, upload_id, number, Bytes::from(buf))
            .await
            .map_err(storage_error)?;
        parts.push((number, etag));
    }
    s.storage
        .complete_multipart(key, upload_id, &parts)
        .await
        .map_err(storage_error)?;
    if s.storage.head_size(key).await.map_err(storage_error)? != Some(size) {
        return Err(ApiError::BadGateway(
            "storage kept a different size than was sent".into(),
        ));
    }
    Ok(())
}

/// Record the asset as `complete` does. Two requests with the same file serialise on its hash: the one that finds the asset
/// live already is told so (`exists`) and its own pending row is dropped (the object is the same bytes at the same key).
/// `hold_album` is a title to hold for a new photo (see the module docs); it is recorded before the row exists, so the metadata
/// job cannot finish first. Returns the asset and whether this request made it live.
async fn register(
    s: &AppState,
    owner: Uuid,
    upload_id: &str,
    up: &UploadRow,
    hold_album: Option<&str>,
) -> ApiResult<(Uuid, bool)> {
    if let Some(title) = hold_album {
        let payload = takeout::Payload {
            albums: vec![title.to_string()],
            ..takeout::Payload::default()
        };
        takeout::record(&s.db, owner, &up.sha256, &payload).await?;
    }
    let mut tx = s.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("one-request:{owner}:{}", keys::hex(&up.sha256)))
        .execute(&mut *tx)
        .await?;
    if let Some(asset_id) = live_asset_in(&mut tx, owner, &up.sha256).await? {
        sqlx::query("DELETE FROM uploads WHERE upload_id = $1")
            .bind(upload_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok((asset_id, false));
    }
    let (asset_id, _) = super::register_in(&mut tx, owner, upload_id, up).await?;
    tx.commit().await?;
    Ok((asset_id, true))
}

async fn live_asset_in(tx: &mut sqlx::PgConnection, owner: Uuid, sha: &[u8]) -> ApiResult<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM assets WHERE owner_id = $1 AND sha256 = $2 AND deleted_at IS NULL")
            .bind(owner)
            .bind(sha)
            .fetch_optional(tx)
            .await?,
    )
}
