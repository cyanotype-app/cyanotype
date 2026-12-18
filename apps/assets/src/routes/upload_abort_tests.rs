//! `DELETE /assets/uploads/{id}`: giving up an unfinished upload releases its parts and the bytes it reserved against the
//! quota and the daily cap, only for its owner, any number of times, and cleanly against a `complete` racing it.
//! Needs an S3 API (`S3_ENDPOINT`...); the tests return early without one.
use axum::{Router, http::StatusCode};
use cyanotype_core::{limits::Limits, storage::Storage};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::testutil::{TestDb, app_with_s3, send, user};

fn sha_of(n: u128) -> String {
    format!("{:064x}", n + 2_000_000)
}

async fn declare(app: &Router, key: &str, sha: &str, size: i64) -> (StatusCode, Value) {
    send(
        app,
        "POST",
        "/assets/check",
        key,
        Some(json!({"sha256": sha, "size_bytes": size, "filename": "IMG_1.jpg", "content_type": "image/jpeg", "transport": "proxy"})),
    )
    .await
}

async fn abort(app: &Router, key: &str, upload_id: &str) -> StatusCode {
    send(app, "DELETE", &format!("/assets/uploads/{upload_id}"), key, None)
        .await
        .0
}

async fn limits(pool: &sqlx::PgPool, uid: Uuid, quota: Option<i64>, daily: Option<i64>) {
    cyanotype_core::limits::set(
        pool,
        uid,
        Limits {
            quota_bytes: quota,
            daily_upload_bytes: daily,
            max_file_bytes: None,
        },
    )
    .await
    .unwrap();
}

async fn upload_key(pool: &sqlx::PgPool, upload_id: &str) -> String {
    sqlx::query_scalar("SELECT key FROM uploads WHERE upload_id = $1")
        .bind(upload_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pending(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM uploads")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Declares `size` bytes and stores one part of that size straight in storage; returns (upload_id, key, etag).
async fn declared_with_part(
    app: &Router,
    storage: &Storage,
    pool: &sqlx::PgPool,
    key: &str,
    n: u128,
    size: usize,
) -> (String, String, String) {
    let (s, check) = declare(app, key, &sha_of(n), size as i64).await;
    assert_eq!(s, StatusCode::OK, "{check}");
    let upload_id = check["upload_id"].as_str().unwrap().to_string();
    let okey = upload_key(pool, &upload_id).await;
    let etag = storage
        .upload_part(&okey, &upload_id, 1, vec![7u8; size].into())
        .await
        .unwrap();
    (upload_id, okey, etag)
}

#[tokio::test]
async fn aborting_removes_the_row_and_the_parts_and_a_second_call_is_a_404() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = app_with_s3(&t.pool) else {
        t.teardown().await;
        return;
    };
    let (_, key) = user(&t.pool, "a@example.com").await;
    let (upload_id, okey, etag) = declared_with_part(&app, &storage, &t.pool, &key, 1, 10).await;
    assert!(storage.list_parts(&okey, &upload_id).await.unwrap().is_some());

    assert_eq!(abort(&app, &key, &upload_id).await, StatusCode::NO_CONTENT);
    assert_eq!(pending(&t.pool).await, 0);
    assert!(
        storage.list_parts(&okey, &upload_id).await.unwrap().is_none(),
        "the multipart upload is gone"
    );
    assert!(storage.head_size(&okey).await.unwrap().is_none());

    // Again: nothing left to abort, and the same 404 as an id that never existed.
    assert_eq!(abort(&app, &key, &upload_id).await, StatusCode::NOT_FOUND);
    assert_eq!(abort(&app, &key, "never-existed").await, StatusCode::NOT_FOUND);
    // A complete or a part for it is a 404 too, not a server error.
    let (s, _) = send(
        &app,
        "POST",
        "/assets/complete",
        &key,
        Some(json!({"upload_id": upload_id, "parts": [{"number": 1, "etag": etag}]})),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // The same content can be declared again and gets a fresh upload.
    let (s, again) = declare(&app, &key, &sha_of(1), 10).await;
    assert_eq!(s, StatusCode::OK, "{again}");
    assert_ne!(again["upload_id"].as_str().unwrap(), upload_id);
    t.teardown().await;
}

#[tokio::test]
async fn only_the_owner_can_abort_and_anyone_else_gets_the_same_404() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = app_with_s3(&t.pool) else {
        t.teardown().await;
        return;
    };
    let (_, owner) = user(&t.pool, "a@example.com").await;
    let (_, other) = user(&t.pool, "b@example.com").await;
    let (upload_id, okey, _) = declared_with_part(&app, &storage, &t.pool, &owner, 1, 10).await;
    assert_eq!(abort(&app, &other, &upload_id).await, StatusCode::NOT_FOUND);
    assert_eq!(pending(&t.pool).await, 1, "someone else's call changes nothing");
    assert!(storage.list_parts(&okey, &upload_id).await.unwrap().is_some());
    // No credentials at all: refused before the id is looked at.
    let (s, _) = send(
        &app,
        "DELETE",
        &format!("/assets/uploads/{upload_id}"),
        "cyk_nope",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(abort(&app, &owner, &upload_id).await, StatusCode::NO_CONTENT);
    t.teardown().await;
}

#[tokio::test]
async fn an_aborted_upload_stops_counting_towards_the_quota_and_the_daily_cap() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, _)) = app_with_s3(&t.pool) else {
        t.teardown().await;
        return;
    };
    let (uid, key) = user(&t.pool, "a@example.com").await;

    limits(&t.pool, uid, Some(1000), None).await;
    let (_, first) = declare(&app, &key, &sha_of(1), 1000).await;
    let first = first["upload_id"].as_str().unwrap().to_string();
    assert_eq!(
        declare(&app, &key, &sha_of(2), 1).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(abort(&app, &key, &first).await, StatusCode::NO_CONTENT);
    let (s, second) = declare(&app, &key, &sha_of(2), 1000).await;
    assert_eq!(s, StatusCode::OK, "{second}");
    abort(&app, &key, second["upload_id"].as_str().unwrap()).await;

    limits(&t.pool, uid, None, Some(1000)).await;
    let (_, third) = declare(&app, &key, &sha_of(3), 1000).await;
    let (s, body) = declare(&app, &key, &sha_of(4), 1).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "daily_cap_exceeded");
    assert_eq!(
        abort(&app, &key, third["upload_id"].as_str().unwrap()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(declare(&app, &key, &sha_of(4), 1000).await.0, StatusCode::OK);
    t.teardown().await;
}

#[tokio::test]
async fn a_completed_upload_cannot_be_aborted_and_its_photo_is_untouched() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = app_with_s3(&t.pool) else {
        t.teardown().await;
        return;
    };
    let (_, key) = user(&t.pool, "a@example.com").await;
    let (upload_id, okey, etag) = declared_with_part(&app, &storage, &t.pool, &key, 1, 10).await;
    let (s, done) = send(
        &app,
        "POST",
        "/assets/complete",
        &key,
        Some(json!({"upload_id": upload_id, "parts": [{"number": 1, "etag": etag}]})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{done}");
    assert_eq!(abort(&app, &key, &upload_id).await, StatusCode::NOT_FOUND);
    assert_eq!(storage.head_size(&okey).await.unwrap(), Some(10));
    let assets: i64 = sqlx::query_scalar("SELECT count(*) FROM assets")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(assets, 1);
    t.teardown().await;
}

#[tokio::test]
async fn an_abort_racing_a_complete_leaves_either_a_whole_photo_or_nothing() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = app_with_s3(&t.pool) else {
        t.teardown().await;
        return;
    };
    let (_, key) = user(&t.pool, "a@example.com").await;
    for n in 0..12u128 {
        let (upload_id, okey, etag) = declared_with_part(&app, &storage, &t.pool, &key, 10 + n, 10).await;
        let complete = send(
            &app,
            "POST",
            "/assets/complete",
            &key,
            Some(json!({"upload_id": upload_id, "parts": [{"number": 1, "etag": etag}]})),
        );
        let (c, a) = tokio::join!(complete, abort(&app, &key, &upload_id));
        let asset: Option<(i64,)> = sqlx::query_as("SELECT size_bytes FROM assets WHERE original_key = $1")
            .bind(&okey)
            .fetch_optional(&t.pool)
            .await
            .unwrap();
        // Never a pending row left behind, whichever won.
        assert_eq!(
            pending(&t.pool).await,
            0,
            "round {n}: complete {} {}, abort {a}",
            c.0,
            c.1
        );
        match asset {
            // Complete won: a 201, the whole object stored (the abort then saw nothing to abort, 204 or 404).
            Some((size,)) => {
                assert_eq!(c.0, StatusCode::CREATED, "round {n}: {}", c.1);
                assert_eq!(size, 10);
                assert_eq!(
                    storage.head_size(&okey).await.unwrap(),
                    Some(10),
                    "round {n}: asset with missing parts"
                );
                assert!(
                    a == StatusCode::NO_CONTENT || a == StatusCode::NOT_FOUND,
                    "round {n}: {a}"
                );
            }
            // Abort won: a 204, the complete a clean 404, no object and no photo.
            None => {
                assert_eq!(a, StatusCode::NO_CONTENT, "round {n}");
                assert_eq!(c.0, StatusCode::NOT_FOUND, "round {n}: {}", c.1);
                assert!(
                    storage.head_size(&okey).await.unwrap().is_none(),
                    "round {n}: object without a photo"
                );
            }
        }
    }
    t.teardown().await;
}

#[tokio::test]
async fn the_stale_sweep_uses_the_same_abort() {
    let Some(t) = TestDb::new().await else { return };
    let Some((app, storage)) = app_with_s3(&t.pool) else {
        t.teardown().await;
        return;
    };
    let (_, key) = user(&t.pool, "a@example.com").await;
    let (upload_id, okey, _) = declared_with_part(&app, &storage, &t.pool, &key, 1, 10).await;
    sqlx::query("UPDATE uploads SET created_at = now() - interval '8 days'")
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(crate::janitor::sweep(&t.pool, &storage, 7).await.unwrap(), 1);
    assert_eq!(pending(&t.pool).await, 0);
    assert!(storage.list_parts(&okey, &upload_id).await.unwrap().is_none());
    t.teardown().await;
}
