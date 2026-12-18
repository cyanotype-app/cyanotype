//! `POST /assets/check/known` over a real Postgres (skipped without `DATABASE_URL`): the exact-match rule (each of name, size and
//! modified time differing is "not known"), ambiguity, the trash, hidden / archived / stacked photos, owner isolation, the batch
//! limits and the query plan. See `known.rs` for the rule itself.
use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::testutil::{TestDb, app, send, user};

const T: &str = "2024-05-01T10:20:30.123Z";

/// An asset with a modified time (`None`: stored without one); its sha256 is the hash of `salt`, so same-triple twins can differ.
async fn stored(pool: &PgPool, owner: Uuid, name: &str, size: i64, mtime: Option<&str>, salt: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes, file_modified_at)
         VALUES ($1, sha256($2::bytea), $3, $4, 'image/jpeg', $5, $6::timestamptz) RETURNING id",
    )
    .bind(owner)
    .bind(format!("{salt}{name}{size}"))
    .bind(format!("originals/{owner}/{salt}{name}"))
    .bind(name)
    .bind(size)
    .bind(mtime)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn ask(app: &Router, key: &str, files: Value) -> (StatusCode, Value) {
    send(app, "POST", "/assets/check/known", key, Some(json!({ "files": files }))).await
}

fn f(name: &str, size: i64, at: &str) -> Value {
    json!({"filename": name, "size_bytes": size, "file_modified_at": at})
}

fn known(v: &Value) -> Vec<Option<String>> {
    v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            e["known"]
                .as_bool()
                .unwrap()
                .then(|| e["asset_id"].as_str().unwrap().to_string())
        })
        .collect()
}

#[tokio::test]
async fn only_an_exact_name_size_and_time_is_known() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    let id = stored(&t.pool, uid, "IMG_1.CR3", 1000, Some(T), "").await;
    let (s, v) = ask(
        &app,
        &key,
        json!([
            f("IMG_1.CR3", 1000, T),                               // all three
            f("IMG_2.CR3", 1000, T),                               // name differs
            f("img_1.cr3", 1000, T),                               // case differs: no folding
            f("IMG_1.CR3", 1001, T),                               // size differs
            f("IMG_1.CR3", 1000, "2024-05-01T10:20:30.124Z"),      // one millisecond later
            f("IMG_1.CR3", 1000, "2024-05-01T10:20:31.123Z"),      // one second later
            f("IMG_1.CR3", 1000, "2024-05-01T10:20:30.123456Z"),   // finer than the browser gave
            f("IMG_1.CR3", 1000, "2024-05-01T05:20:30.123-05:00"), // same instant, other offset: equal
            f("IMG_1.CR3 ", 1000, T),                              // trailing space
        ]),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = id.to_string();
    assert_eq!(
        known(&v),
        [Some(id.clone()), None, None, None, None, None, None, Some(id), None],
        "{v}"
    );
    t.teardown().await;
}

#[tokio::test]
async fn unicode_forms_are_not_folded_and_a_missing_stored_time_never_matches() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    stored(&t.pool, uid, "caf\u{e9}.jpg", 5, Some(T), "").await; // NFC
    stored(&t.pool, uid, "none.jpg", 5, None, "").await;
    let (_, v) = ask(
        &app,
        &key,
        json!([
            f("caf\u{e9}.jpg", 5, T),
            f("cafe\u{301}.jpg", 5, T),
            f("none.jpg", 5, T),
            f("none.jpg", 5, "1970-01-01T00:00:00Z")
        ]),
    )
    .await;
    let k = known(&v);
    assert!(k[0].is_some(), "{v}");
    assert!(k[1].is_none() && k[2].is_none() && k[3].is_none(), "{v}");
    t.teardown().await;
}

#[tokio::test]
async fn trash_hidden_archived_stacks_and_pairs_follow_the_hash_check() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    let trashed = stored(&t.pool, uid, "trashed.jpg", 7, Some(T), "").await;
    sqlx::query("UPDATE assets SET deleted_at = now() WHERE id = $1")
        .bind(trashed)
        .execute(&t.pool)
        .await
        .unwrap();
    let purging = stored(&t.pool, uid, "purging.jpg", 7, Some(T), "").await;
    sqlx::query("UPDATE assets SET deleted_at = now(), purging_at = now() WHERE id = $1")
        .bind(purging)
        .execute(&t.pool)
        .await
        .unwrap();
    let hidden = stored(&t.pool, uid, "hidden.jpg", 7, Some(T), "").await;
    sqlx::query("UPDATE assets SET hidden = true WHERE id = $1")
        .bind(hidden)
        .execute(&t.pool)
        .await
        .unwrap();
    let archived = stored(&t.pool, uid, "archived.jpg", 7, Some(T), "").await;
    sqlx::query("UPDATE assets SET archived = true WHERE id = $1")
        .bind(archived)
        .execute(&t.pool)
        .await
        .unwrap();
    let cover = stored(&t.pool, uid, "cover.jpg", 7, Some(T), "").await;
    let member = stored(&t.pool, uid, "member.jpg", 7, Some(T), "").await;
    sqlx::query("UPDATE assets SET stack_id = $1 WHERE id IN ($1, $2)")
        .bind(cover)
        .bind(member)
        .execute(&t.pool)
        .await
        .unwrap();
    let jpeg = stored(&t.pool, uid, "pair.jpg", 7, Some(T), "").await;
    let raw = stored(&t.pool, uid, "pair.CR3", 7, Some(T), "").await;
    sqlx::query("UPDATE assets SET primary_id = $1 WHERE id = $2")
        .bind(jpeg)
        .bind(raw)
        .execute(&t.pool)
        .await
        .unwrap();
    let (s, v) = ask(
        &app,
        &key,
        json!(
            [
                "trashed.jpg",
                "purging.jpg",
                "hidden.jpg",
                "archived.jpg",
                "cover.jpg",
                "member.jpg",
                "pair.jpg",
                "pair.CR3"
            ]
            .map(|n| f(n, 7, T))
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (h, a, c, m, p, r) = (hidden, archived, cover, member, jpeg, raw);
    let want: Vec<Option<String>> = [None, None, Some(h), Some(a), Some(c), Some(m), Some(p), Some(r)]
        .map(|o: Option<Uuid>| o.map(|u| u.to_string()))
        .to_vec();
    assert_eq!(
        known(&v),
        want,
        "trash and a purge in progress are not known; the rest are in the library: {v}"
    );
    t.teardown().await;
}

#[tokio::test]
async fn a_triple_held_by_two_assets_is_not_known() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    stored(&t.pool, uid, "twin.jpg", 9, Some(T), "a").await;
    stored(&t.pool, uid, "twin.jpg", 9, Some(T), "b").await; // different content, same triple
    let live = stored(&t.pool, uid, "half.jpg", 9, Some(T), "a").await;
    let gone = stored(&t.pool, uid, "half.jpg", 9, Some(T), "b").await; // a trashed twin of a live asset: still ambiguous
    sqlx::query("UPDATE assets SET deleted_at = now() WHERE id = $1")
        .bind(gone)
        .execute(&t.pool)
        .await
        .unwrap();
    let lone = stored(&t.pool, uid, "lone.jpg", 9, Some(T), "a").await;
    let (_, v) = ask(
        &app,
        &key,
        json!([f("twin.jpg", 9, T), f("half.jpg", 9, T), f("lone.jpg", 9, T)]),
    )
    .await;
    assert_eq!(known(&v), [None, None, Some(lone.to_string())], "{v}");
    let _ = live;
    t.teardown().await;
}

#[tokio::test]
async fn libraries_are_separate() {
    let Some(t) = TestDb::new().await else { return };
    let (alice, alice_key) = user(&t.pool, "a@example.com").await;
    let (_, bob_key) = user(&t.pool, "b@example.com").await;
    let app = app(&t.pool);
    let id = stored(&t.pool, alice, "mine.jpg", 3, Some(T), "").await;
    let (_, v) = ask(&app, &bob_key, json!([f("mine.jpg", 3, T)])).await;
    assert_eq!(
        known(&v),
        [None],
        "bob's answer says nothing about alice's library: {v}"
    );
    assert_eq!(v.to_string(), r#"{"files":[{"known":false}]}"#);
    let (_, v) = ask(&app, &alice_key, json!([f("mine.jpg", 3, T)])).await;
    assert_eq!(known(&v), [Some(id.to_string())]);
    // Alice's twin does not make Bob's own file ambiguous, and Bob's own file is known to Bob only.
    let bobs = stored(
        &t.pool,
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'b@example.com'")
            .fetch_one(&t.pool)
            .await
            .unwrap(),
        "mine.jpg",
        3,
        Some(T),
        "x",
    )
    .await;
    let (_, v) = ask(&app, &bob_key, json!([f("mine.jpg", 3, T)])).await;
    assert_eq!(known(&v), [Some(bobs.to_string())]);
    let (_, v) = ask(&app, &alice_key, json!([f("mine.jpg", 3, T)])).await;
    assert_eq!(known(&v), [Some(id.to_string())]);
    t.teardown().await;
}

#[tokio::test]
async fn bad_entries_are_not_known_and_the_batch_is_bounded() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, key) = user(&t.pool, "a@example.com").await;
    let app = app(&t.pool);
    let id = stored(&t.pool, uid, "ok.jpg", 4, Some(T), "").await;
    let (s, v) = ask(
        &app,
        &key,
        json!([
            {"filename": "ok.jpg", "size_bytes": 4},                  // no time
            {"filename": "ok.jpg", "size_bytes": 4, "file_modified_at": null},
            f("ok.jpg", 0, T),
            f("ok.jpg", -4, T),
            f("", 4, T),
            f("nul\u{0}.jpg", 4, T),
            f(&"x".repeat(5000), 4, T),
            f("ok.jpg", 4, T),
        ]),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        known(&v),
        [None, None, None, None, None, None, None, Some(id.to_string())]
    );
    let (s, v) = ask(&app, &key, json!([])).await;
    assert_eq!((s, known(&v)), (StatusCode::OK, vec![]));
    // Exactly the limit is fine, one more is refused, and an oversized body is refused before it is parsed.
    let at_limit: Vec<Value> = (0..200).map(|i| f(&format!("f{i}.jpg"), 4, T)).collect();
    let (s, v) = ask(&app, &key, json!(at_limit)).await;
    assert_eq!((s, v["files"].as_array().unwrap().len()), (StatusCode::OK, 200));
    let over: Vec<Value> = (0..201).map(|i| f(&format!("f{i}.jpg"), 4, T)).collect();
    let (s, _) = ask(&app, &key, json!(over)).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let huge: Vec<Value> = (0..200).map(|_| f(&"y".repeat(4000), 4, T)).collect();
    let (s, _) = ask(&app, &key, json!(huge)).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    let (s, _) = send(
        &app,
        "POST",
        "/assets/check/known",
        "cyk_nope",
        Some(json!({"files": []})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    t.teardown().await;
}

#[tokio::test]
async fn the_lookup_uses_the_size_and_time_index() {
    let Some(t) = TestDb::new().await else { return };
    let (uid, _) = user(&t.pool, "a@example.com").await;
    for i in 0..300 {
        stored(&t.pool, uid, &format!("p{i}.jpg"), 100 + i, Some(T), "").await;
    }
    sqlx::query("ANALYZE assets").execute(&t.pool).await.unwrap();
    let mut tx = t.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let plan: Vec<(String,)> = sqlx::query_as(&format!("EXPLAIN {}", super::known::LOOKUP_SQL))
        .bind(uid)
        .bind(vec![0i32, 1])
        .bind(vec!["p0.jpg".to_string(), "p1.jpg".to_string()])
        .bind(vec![100i64, 101])
        .bind(vec![time::OffsetDateTime::now_utc(); 2])
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let plan = plan.into_iter().map(|r| r.0).collect::<Vec<_>>().join("\n");
    assert!(plan.contains("assets_known_idx"), "index not used:\n{plan}");
    assert!(
        !plan.contains("Seq Scan on assets"),
        "sequential scan of assets:\n{plan}"
    );
    t.teardown().await;
}
