//! `POST /assets/upload`, a whole photo in one request (docs/import.md, "One-request upload"): created, dedupe, the trash, the
//! limits with and without `Content-Length`, the size cap, albums, scopes and bodies that fail. Needs a Postgres, and an S3 API
//! (the `S3_*` variables) wherever a file is stored; those tests return early without one.
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use bytes::Bytes;
use cyanotype_core::{keys, limits::Limits, storage::Storage, takeout};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use super::single_upload::MAX_BODY_BYTES;
use crate::testutil::{TestDb, app, app_with_s3, asset, send, session, user};

/// Bytes that differ per `seed` (and per run).
fn photo(seed: &str, len: usize) -> Vec<u8> {
    let mut v = format!("{seed}-{}", Uuid::new_v4()).into_bytes();
    v.resize(len.max(v.len()), b'x');
    v
}

fn sha_hex(bytes: &[u8]) -> String {
    keys::hex(&Sha256::digest(bytes))
}

/// One request: the body, with `Content-Length` when `length` is set (a router driven directly has no HTTP layer to add it).
async fn post_raw(
    app: &Router,
    auth: (&str, &str),
    query: &str,
    body: Body,
    length: Option<usize>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method("POST")
        .uri(format!("/assets/upload?{query}"))
        .header(header::CONTENT_TYPE, "image/jpeg");
    if !auth.0.is_empty() {
        b = b.header(auth.0, auth.1);
    }
    if let Some(n) = length {
        b = b.header(header::CONTENT_LENGTH, n);
    }
    let res = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

fn bearer(key: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {key}"))
}

async fn upload(app: &Router, key: &str, query: &str, bytes: &[u8], with_length: bool) -> (StatusCode, Value) {
    let (h, v) = bearer(key);
    post_raw(
        app,
        (h, &v),
        query,
        Body::from(bytes.to_vec()),
        with_length.then_some(bytes.len()),
    )
    .await
}

async fn with_s3(t: &TestDb) -> Option<(Router, Storage)> {
    app_with_s3(&t.pool)
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn originals(storage: &Storage, owner: Uuid) -> usize {
    storage
        .list_versions(&format!("originals/{owner}/"))
        .await
        .unwrap()
        .len()
}

/// Nothing half-made: no pending upload and no object for this account.
async fn nothing_left(pool: &PgPool, storage: &Storage, owner: Uuid) {
    assert_eq!(count(pool, "uploads").await, 0, "a pending upload row is left");
    assert_eq!(originals(storage, owner).await, 0, "an object is left in the bucket");
}

async fn set_limits(pool: &PgPool, uid: Uuid, quota: Option<i64>, daily: Option<i64>, max_file: Option<i64>) {
    cyanotype_core::limits::set(
        pool,
        uid,
        Limits {
            quota_bytes: quota,
            daily_upload_bytes: daily,
            max_file_bytes: max_file,
        },
    )
    .await
    .unwrap();
}

async fn albums_of(pool: &PgPool, owner: Uuid) -> Vec<(Uuid, String, i64)> {
    sqlx::query_as(
        "SELECT a.id, a.title, (SELECT count(*) FROM album_assets x WHERE x.album_id = a.id)
         FROM albums a WHERE a.owner_id = $1 ORDER BY a.created_at, a.id",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_file_is_stored_registered_and_queued() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let bytes = photo("created", 1234);
    let (s, v) = upload(
        &app,
        &key,
        "filename=IMG_0001.JPG&modified_at=2024-05-01T10%3A20%3A30%2B02%3A00",
        &bytes,
        true,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["status"], "created");
    let id: Uuid = v["asset_id"].as_str().unwrap().parse().unwrap();

    let (sha, name, ctype, size, mtime, okey): (String, String, String, i64, Option<String>, String) = sqlx::query_as(
        "SELECT encode(sha256,'hex'), original_name, content_type, size_bytes, file_modified_at::text, original_key
         FROM assets WHERE id = $1 AND owner_id = $2",
    )
    .bind(id)
    .bind(uid)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        (sha, name, ctype, size),
        (sha_hex(&bytes), "IMG_0001.JPG".into(), "image/jpeg".into(), 1234)
    );
    assert!(mtime.unwrap().starts_with("2024-05-01 08:20:30"), "stored in UTC");
    assert_eq!(okey, keys::original(uid, &Sha256::digest(&bytes).into(), "jpg"));
    assert_eq!(storage.head_size(&okey).await.unwrap(), Some(1234));
    assert_eq!(storage.get_bytes(&okey).await.unwrap(), bytes);
    // The same jobs and counters as `complete`.
    let mut jobs: Vec<String> = sqlx::query_scalar("SELECT kind FROM jobs WHERE asset_id = $1")
        .bind(id)
        .fetch_all(&t.pool)
        .await
        .unwrap();
    jobs.sort();
    assert_eq!(jobs, ["metadata", "thumbnail"]);
    let logged: i64 = sqlx::query_scalar("SELECT coalesce(sum(bytes), 0)::bigint FROM upload_log WHERE owner_id = $1")
        .bind(uid)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(logged, 1234);
    assert_eq!(count(&t.pool, "uploads").await, 0);
    t.teardown().await;
}

#[tokio::test]
async fn a_file_over_one_part_is_stored_whole_without_a_length_header() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    // Two parts (16 MiB each at most), sent in many frames and with no Content-Length.
    let bytes = photo("big", 17 * 1024 * 1024 + 5);
    let frames: Vec<Result<Bytes, std::io::Error>> =
        bytes.chunks(1 << 20).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    let (h, v) = bearer(&key);
    let (s, body) = post_raw(
        &app,
        (h, &v),
        "filename=big.mov",
        Body::from_stream(futures_util::stream::iter(frames)),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let okey: String = sqlx::query_scalar("SELECT original_key FROM assets WHERE owner_id = $1")
        .bind(uid)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert!(okey.ends_with(".mov"));
    assert_eq!(storage.head_size(&okey).await.unwrap(), Some(bytes.len() as i64));
    assert_eq!(sha_hex(&storage.get_bytes(&okey).await.unwrap()), sha_hex(&bytes));
    t.teardown().await;
}

#[tokio::test]
async fn the_same_file_again_is_exists_and_uses_nothing() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let bytes = photo("twice", 500);
    let (_, first) = upload(&app, &key, "filename=a.jpg", &bytes, true).await;
    // Another name, no length: the content decides.
    let (s, second) = upload(&app, &key, "filename=other-name.jpg", &bytes, false).await;
    assert_eq!(s, StatusCode::OK, "{second}");
    assert_eq!(second["status"], "exists");
    assert_eq!(second["asset_id"], first["asset_id"]);
    assert_eq!(count(&t.pool, "assets").await, 1);
    assert_eq!(count(&t.pool, "upload_log").await, 1);
    assert_eq!(originals(&storage, uid).await, 1);

    // A live copy is answered before the limits: with the quota used up it is still `exists`.
    set_limits(&t.pool, uid, Some(1), None, None).await;
    let (s, v) = upload(&app, &key, "filename=a.jpg", &bytes, false).await;
    assert_eq!((s, v["status"].as_str()), (StatusCode::OK, Some("exists")), "{v}");
    t.teardown().await;
}

#[tokio::test]
async fn a_trashed_copy_comes_back_and_counts_as_created() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, _)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let bytes = photo("trashed", 300);
    let (_, first) = upload(&app, &key, "filename=a.jpg", &bytes, true).await;
    let id = first["asset_id"].as_str().unwrap();
    let (s, _) = send(&app, "POST", "/assets/trash", &key, Some(json!({"ids": [id]}))).await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = upload(&app, &key, "filename=a.jpg&album=Back", &bytes, true).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["asset_id"], first["asset_id"]);
    let trashed: Option<String> = sqlx::query_scalar("SELECT deleted_at::text FROM assets WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert!(trashed.is_none());
    assert_eq!(count(&t.pool, "assets").await, 1);
    // The revived photo is in the library already, so its album is added at once, not held for a job.
    let albums = albums_of(&t.pool, uid).await;
    assert_eq!(
        albums.iter().map(|a| (a.1.as_str(), a.2)).collect::<Vec<_>>(),
        [("Back", 1)]
    );
    t.teardown().await;
}

#[tokio::test]
async fn a_photo_being_purged_is_a_conflict_and_leaves_nothing() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let bytes = photo("purging", 300);
    let (_, first) = upload(&app, &key, "filename=a.jpg", &bytes, true).await;
    sqlx::query("UPDATE assets SET deleted_at = now(), purging_at = now() WHERE id = $1::uuid")
        .bind(first["asset_id"].as_str().unwrap())
        .execute(&t.pool)
        .await
        .unwrap();
    let before = originals(&storage, uid).await;
    let (s, v) = upload(&app, &key, "filename=a.jpg", &bytes, true).await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(count(&t.pool, "uploads").await, 0);
    assert_eq!(originals(&storage, uid).await, before);
    t.teardown().await;
}

#[tokio::test]
async fn every_limit_refuses_with_and_without_a_length_and_leaves_nothing() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    for with_length in [true, false] {
        let (uid, key) = user(&t.pool, &format!("limits-{with_length}@example.com")).await;

        // The largest file.
        set_limits(&t.pool, uid, None, None, Some(100)).await;
        let (s, v) = upload(&app, &key, "filename=a.jpg", &photo("max", 101), with_length).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
        assert_eq!(
            (v["code"].as_str(), v["max_file_bytes"].as_i64()),
            (Some("file_too_large"), Some(100))
        );
        let (s, _) = upload(&app, &key, "filename=a.jpg", &photo("max", 100), with_length).await;
        assert_eq!(s, StatusCode::CREATED, "exactly the largest file is allowed");
        sqlx::query("DELETE FROM assets WHERE owner_id = $1")
            .bind(uid)
            .execute(&t.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM upload_log WHERE owner_id = $1")
            .bind(uid)
            .execute(&t.pool)
            .await
            .unwrap();

        // The quota (what is stored counts).
        set_limits(&t.pool, uid, Some(1000), None, None).await;
        let stored = asset(&t.pool, uid, &format!("stored-{with_length}.jpg")).await;
        sqlx::query("UPDATE assets SET size_bytes = 900 WHERE id = $1")
            .bind(stored)
            .execute(&t.pool)
            .await
            .unwrap();
        let (s, v) = upload(&app, &key, "filename=a.jpg", &photo("quota", 101), with_length).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
        assert_eq!(v["code"], "quota_exceeded");
        assert_eq!(
            (v["stored_bytes"].as_i64(), v["remaining_bytes"].as_i64()),
            (Some(900), Some(100))
        );
        sqlx::query("DELETE FROM assets WHERE owner_id = $1")
            .bind(uid)
            .execute(&t.pool)
            .await
            .unwrap();

        // The daily cap: a file bigger than the whole cap, then one that does not fit in what is left.
        set_limits(&t.pool, uid, None, Some(100), None).await;
        let (s, v) = upload(&app, &key, "filename=a.jpg", &photo("cap", 101), with_length).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("file_exceeds_daily_cap")),
            "{v}"
        );
        let (s, _) = upload(&app, &key, "filename=a.jpg", &photo("cap1", 60), with_length).await;
        assert_eq!(s, StatusCode::CREATED);
        let (s, v) = upload(&app, &key, "filename=b.jpg", &photo("cap2", 60), with_length).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (StatusCode::TOO_MANY_REQUESTS, Some("daily_cap_exceeded")),
            "{v}"
        );
        assert!(v["retry_after_secs"].as_u64().unwrap() > 0);

        // Only the two files that were allowed (the largest one and the first under the cap) are stored.
        assert_eq!(count(&t.pool, "uploads").await, 0);
        assert_eq!(originals(&storage, uid).await, 2, "refused files left objects");
    }
    t.teardown().await;
}

#[tokio::test]
async fn a_body_over_the_cap_is_refused_as_declared_or_as_received() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    let (h, v) = bearer(&key);

    // Declared: refused before the body is read (it is not even sent).
    let (s, body) = post_raw(
        &app,
        (h, &v),
        "filename=a.mov",
        Body::empty(),
        Some(MAX_BODY_BYTES as usize + 1),
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["code"], "upload_too_large");
    assert_eq!(body["max_bytes"], MAX_BODY_BYTES);
    assert!(body["error"].as_str().unwrap().contains("90 MB"));

    // Not declared: refused when the received bytes pass the cap, however they are framed.
    let mb = Bytes::from(vec![7u8; 1_000_000]);
    let frames: Vec<Result<Bytes, std::io::Error>> = (0..91).map(|_| Ok(mb.clone())).collect();
    let (s, body) = post_raw(
        &app,
        (h, &v),
        "filename=a.mov",
        Body::from_stream(futures_util::stream::iter(frames)),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["code"], "upload_too_large");
    assert_eq!(count(&t.pool, "assets").await + count(&t.pool, "uploads").await, 0);
    let _ = uid;
    t.teardown().await;
}

#[tokio::test]
async fn a_bad_request_is_refused_before_anything_is_stored() {
    let Some(t) = TestDb::new().await else { return };
    let (_, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    let body = photo("bad", 50);
    for (query, with_length, want) in [
        ("filename=a.jpg", true, "an empty body"),
        ("", true, "no filename"),
        ("filename=", true, "an empty filename"),
        ("filename=%20%20", true, "a blank filename"),
        ("filename=a%00.jpg", true, "a NUL in the filename"),
        ("filename=a.jpg&modified_at=yesterday", true, "a bad time"),
        (
            "filename=a.jpg&modified_at=2024-05-01T10:20:30%2B02:00",
            true,
            "ok: not refused",
        ),
        ("filename=a.jpg&album=%00", true, "a NUL in the album"),
    ] {
        let payload: &[u8] = if want == "an empty body" { &[] } else { &body };
        let (s, v) = upload(&app, &key, query, payload, with_length).await;
        if want.starts_with("ok") {
            // Reaches storage (none here), so anything but a 400 means the parameters were accepted.
            assert_ne!(s, StatusCode::BAD_REQUEST, "{want}: {v}");
        } else {
            assert_eq!(s, StatusCode::BAD_REQUEST, "{want}: {v}");
        }
    }
    // An empty body with no Content-Length at all.
    let (s, v) = upload(&app, &key, "filename=a.jpg", &[], false).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"].as_str().unwrap().contains("empty"));
    // A length that disagrees with the bytes (a proxy that rewrote one of them).
    let (h, a) = bearer(&key);
    let (s, _) = post_raw(
        &app,
        (h, &a),
        "filename=a.jpg",
        Body::from(body.clone()),
        Some(body.len() - 1),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = post_raw(
        &app,
        (h, &a),
        "filename=a.jpg",
        Body::from(body.clone()),
        Some(body.len() + 1),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    t.teardown().await;
}

#[tokio::test]
async fn a_body_that_stops_midway_leaves_nothing_behind() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let (h, v) = bearer(&key);
    let frames: Vec<Result<Bytes, std::io::Error>> = vec![
        Ok(Bytes::from(photo("half", 3_000_000))),
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "client went away",
        )),
    ];
    let (s, body) = post_raw(
        &app,
        (h, &v),
        "filename=a.jpg&album=Never",
        Body::from_stream(futures_util::stream::iter(frames)),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(count(&t.pool, "assets").await, 0);
    assert_eq!(count(&t.pool, "takeout_imports").await, 0);
    assert!(albums_of(&t.pool, uid).await.is_empty());
    nothing_left(&t.pool, &storage, uid).await;
    t.teardown().await;
}

#[tokio::test]
async fn a_storage_failure_leaves_no_pending_upload() {
    let Some(t) = TestDb::new().await else { return };
    // `app` points storage at nothing: the multipart upload cannot start.
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let (s, v) = upload(&app(&t.pool), &key, "filename=a.jpg", &photo("down", 100), true).await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert_eq!(count(&t.pool, "uploads").await, 0);
    assert_eq!(count(&t.pool, "assets").await, 0);
    let _ = uid;
    t.teardown().await;
}

#[tokio::test]
async fn a_spool_file_removes_itself() {
    let spool = super::single_upload::Spool::new_for_test();
    std::fs::write(&spool.0, b"x").unwrap();
    let path = spool.0.clone();
    assert!(path.exists());
    drop(spool);
    assert!(!path.exists());
}

#[tokio::test]
async fn the_album_is_found_by_title_made_once_and_applied_to_a_known_photo() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let (other, other_key) = user(&t.pool, "b@example.com").await;
    let known = photo("known", 400);
    let (_, v) = upload(&app, &key, "filename=a.jpg", &known, true).await;
    let known_id: Uuid = v["asset_id"].as_str().unwrap().parse().unwrap();

    // An ordinary album and a smart one with the same title already exist; another account has one too.
    let ordinary: Uuid = sqlx::query_scalar("INSERT INTO albums (owner_id, title) VALUES ($1, 'Trip') RETURNING id")
        .bind(uid)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let smart: Uuid = sqlx::query_scalar(
        "INSERT INTO albums (owner_id, title, rules) VALUES ($1, 'Smart one', '{\"match\":\"all\",\"rules\":[]}') RETURNING id",
    )
    .bind(uid)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO albums (owner_id, title) VALUES ($1, 'Trip')")
        .bind(other)
        .execute(&t.pool)
        .await
        .unwrap();
    let _ = &other_key;

    // A photo that is in the library already is added at once (no job needed), to the album with exactly that title.
    let (s, v) = upload(&app, &key, "filename=a.jpg&album=Trip", &known, true).await;
    assert_eq!((s, v["status"].as_str()), (StatusCode::OK, Some("exists")), "{v}");
    let members = |album: Uuid| {
        let pool = t.pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>("SELECT asset_id FROM album_assets WHERE album_id = $1")
                .bind(album)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(members(ordinary).await, [known_id]);
    // Again: nothing new, no second album.
    let (s, _) = upload(&app, &key, "filename=a.jpg&album=%20Trip%20", &known, false).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(members(ordinary).await, [known_id]);

    // A smart album of the same title is never filled by hand: a regular one is made beside it.
    let (s, _) = upload(&app, &key, "filename=a.jpg&album=Smart%20one", &known, true).await;
    assert_eq!(s, StatusCode::OK);
    assert!(members(smart).await.is_empty());
    let albums = albums_of(&t.pool, uid).await;
    let smart_title: Vec<_> = albums.iter().filter(|a| a.1 == "Smart one").collect();
    assert_eq!(smart_title.len(), 2);
    assert_eq!(smart_title.iter().map(|a| a.2).sum::<i64>(), 1);

    // Any Unicode title, as percent-encoded UTF-8.
    let (s, _) = upload(
        &app,
        &key,
        "filename=a.jpg&album=Sommerfest%20%E2%98%80%EF%B8%8F%20%E5%86%99%E7%9C%9F",
        &known,
        true,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        albums_of(&t.pool, uid)
            .await
            .iter()
            .any(|a| a.1 == "Sommerfest \u{2600}\u{fe0f} \u{5199}\u{771f}")
    );

    // The other account's album was not touched.
    assert_eq!(albums_of(&t.pool, other).await.iter().map(|a| a.2).sum::<i64>(), 0);
    // A blank album is no album; one over the limit is refused.
    let before = albums_of(&t.pool, uid).await.len();
    let (s, _) = upload(&app, &key, "filename=a.jpg&album=", &known, true).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(albums_of(&t.pool, uid).await.len(), before);
    let long = "x".repeat(201);
    let (s, _) = upload(&app, &key, &format!("filename=a.jpg&album={long}"), &known, true).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let _ = &storage;
    t.teardown().await;
}

#[tokio::test]
async fn a_new_photo_is_held_for_its_album_and_filed_once_processed() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let bytes = photo("fresh", 400);
    let (s, v) = upload(&app, &key, "filename=a.jpg&album=Holiday", &bytes, true).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id: Uuid = v["asset_id"].as_str().unwrap().parse().unwrap();

    // Not in an album yet: held by hash, exactly as a Takeout folder is (the metadata job may still pair it with a RAW).
    assert!(albums_of(&t.pool, uid).await.is_empty());
    let held: Value = sqlx::query_scalar("SELECT payload FROM takeout_imports WHERE owner_id = $1 AND sha256 = $2")
        .bind(uid)
        .bind(Sha256::digest(&bytes).to_vec())
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(held["albums"], json!(["Holiday"]));
    // The worker's takeout job (run here directly) files it.
    takeout::apply(&t.pool, &storage, id).await.unwrap();
    let albums = albums_of(&t.pool, uid).await;
    assert_eq!(
        albums.iter().map(|a| (a.1.as_str(), a.2)).collect::<Vec<_>>(),
        [("Holiday", 1)]
    );
    t.teardown().await;
}

#[tokio::test]
async fn a_raw_paired_behind_a_jpeg_files_its_primary() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, _)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let raw = photo("raw", 300);
    let (_, v) = upload(&app, &key, "filename=IMG_1.CR3", &raw, true).await;
    let raw_id: Uuid = v["asset_id"].as_str().unwrap().parse().unwrap();
    let jpeg_id = asset(&t.pool, uid, "IMG_1.JPG").await;
    sqlx::query("UPDATE assets SET primary_id = $1 WHERE id = $2")
        .bind(jpeg_id)
        .bind(raw_id)
        .execute(&t.pool)
        .await
        .unwrap();
    let (s, v) = upload(&app, &key, "filename=IMG_1.CR3&album=Pairs", &raw, true).await;
    assert_eq!((s, v["status"].as_str()), (StatusCode::OK, Some("exists")), "{v}");
    let member: Vec<Uuid> = sqlx::query_scalar("SELECT asset_id FROM album_assets")
        .fetch_all(&t.pool)
        .await
        .unwrap();
    assert_eq!(member, [jpeg_id]);
    t.teardown().await;
}

#[tokio::test]
async fn parallel_requests_make_one_album_and_one_asset() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, _)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;

    // Six photos already in the library, each sent again at once with a title that does not exist yet.
    let files: Vec<Vec<u8>> = (0..6).map(|i| photo(&format!("par{i}"), 200 + i)).collect();
    for (i, f) in files.iter().enumerate() {
        let (s, _) = upload(&app, &key, &format!("filename=p{i}.jpg"), f, true).await;
        assert_eq!(s, StatusCode::CREATED);
    }
    let sends = files.iter().enumerate().map(|(i, f)| {
        let (app, key) = (app.clone(), key.clone());
        async move {
            upload(&app, &key, &format!("filename=p{i}.jpg&album=Together"), f, i % 2 == 0)
                .await
                .0
        }
    });
    for s in futures_util::future::join_all(sends).await {
        assert_eq!(s, StatusCode::OK);
    }
    let albums = albums_of(&t.pool, uid).await;
    assert_eq!(
        albums.iter().map(|a| (a.1.as_str(), a.2)).collect::<Vec<_>>(),
        [("Together", 6)]
    );

    // The very same new file sent five times at once: one asset, one `created`, no failures.
    let same = photo("same", 700);
    let sends = (0..5).map(|i| {
        let (app, key, same) = (app.clone(), key.clone(), same.clone());
        async move { upload(&app, &key, &format!("filename=s{i}.jpg&album=Twin"), &same, i % 2 == 0).await }
    });
    let results = futures_util::future::join_all(sends).await;
    let created = results.iter().filter(|r| r.0 == StatusCode::CREATED).count();
    let exists = results.iter().filter(|r| r.0 == StatusCode::OK).count();
    assert_eq!((created, exists), (1, 4), "{results:?}");
    let ids: std::collections::HashSet<_> = results.iter().map(|r| r.1["asset_id"].to_string()).collect();
    assert_eq!(ids.len(), 1);
    assert_eq!(count(&t.pool, "assets").await, 7);
    assert_eq!(count(&t.pool, "uploads").await, 0);
    assert_eq!(count(&t.pool, "upload_log").await, 7);
    // Two requests with the same new title at once, both new photos, filed by the worker's job at once: still one album.
    let one = photo("one", 150);
    let two = photo("two", 160);
    let (a, b) = futures_util::future::join(
        upload(&app, &key, "filename=1.jpg&album=Fresh", &one, true),
        upload(&app, &key, "filename=2.jpg&album=Fresh", &two, true),
    )
    .await;
    let (a, b) = (
        a.1["asset_id"].as_str().unwrap().parse().unwrap(),
        b.1["asset_id"].as_str().unwrap().parse().unwrap(),
    );
    let (_, storage) = with_s3(&t).await.unwrap();
    let (ra, rb) = futures_util::future::join(
        takeout::apply(&t.pool, &storage, a),
        takeout::apply(&t.pool, &storage, b),
    )
    .await;
    ra.unwrap();
    rb.unwrap();
    let fresh: Vec<_> = albums_of(&t.pool, uid)
        .await
        .into_iter()
        .filter(|x| x.1 == "Fresh")
        .collect();
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].2, 2);
    t.teardown().await;
}

#[tokio::test]
async fn the_import_scope_uploads_and_a_read_key_or_no_login_does_not() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, _)) = with_s3(&t).await else {
        t.teardown().await;
        return;
    };
    let (uid, _) = user(&t.pool, "a@example.com").await;
    let mut keys = Vec::new();
    for scope in ["import", "full", "read"] {
        let key = format!("cyk_{}", Uuid::new_v4().simple());
        sqlx::query("INSERT INTO api_keys (user_id, name, key_hash, scope) VALUES ($1, $2, $3, $4)")
            .bind(uid)
            .bind(scope)
            .bind(cyanotype_service::auth::sha256(key.as_bytes()))
            .bind(scope)
            .execute(&t.pool)
            .await
            .unwrap();
        keys.push((scope, key));
    }
    // An import key files the photo in an album by title too, and still cannot list, read or change albums.
    let (s, v) = upload(
        &app,
        &keys[0].1,
        "filename=a.jpg&album=Shortcut",
        &photo("import", 100),
        true,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, _) = upload(&app, &keys[1].1, "filename=b.jpg", &photo("full", 100), true).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v) = upload(&app, &keys[2].1, "filename=c.jpg", &photo("read", 100), true).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("insufficient_scope")),
        "{v}"
    );
    let (s, _) = send(&app, "GET", "/assets/albums", &keys[0].1, None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(count(&t.pool, "assets").await, 2);

    // No credentials at all.
    let (s, _) = post_raw(
        &app,
        ("", ""),
        "filename=a.jpg",
        Body::from(photo("anon", 10)),
        Some(10),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    // A login session works as well.
    let (_, cookie) = session(&t.pool, "m@example.com", "member").await;
    let (s, v) = post_raw(
        &app,
        ("cookie", &cookie),
        "filename=d.jpg",
        Body::from(photo("session", 50)),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    t.teardown().await;
}
