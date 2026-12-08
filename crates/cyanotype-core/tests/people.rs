//! People over a real Postgres with pgvector (set `DATABASE_URL`, see `tests/jobs.rs`; without it the tests return early): what a new scan
//! of a photo keeps of the owner's decisions, the grouping run (who joins whom, who never moves), the request queue, the "Is this X?"
//! suggestions and the cascades. The arithmetic itself is unit-tested in `people_math`.
use cyanotype_core::{
    db,
    faces::{self, Model, NewFace, VERSION},
    jobs, people,
};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use uuid::Uuid;

const DIM: usize = faces::SFACE.dim;
const MODEL: &str = faces::SFACE.name;

struct TestDb {
    pool: PgPool,
    admin_url: String,
    name: String,
}

impl TestDb {
    async fn new() -> Option<Self> {
        let admin_url = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty())?;
        let name = format!("cyanotype_test_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&admin_url).await.unwrap();
        admin.execute(format!("CREATE DATABASE {name}").as_str()).await.unwrap();
        let (base, _) = admin_url.rsplit_once('/').unwrap();
        let pool = db::connect(&format!("{base}/{name}")).await.unwrap();
        db::migrate(&pool).await.unwrap();
        Some(Self { pool, admin_url, name })
    }

    async fn teardown(self) {
        self.pool.close().await;
        let mut admin = PgConnection::connect(&self.admin_url).await.unwrap();
        admin
            .execute(format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name).as_str())
            .await
            .unwrap();
    }
}

async fn user(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (email, password_hash) VALUES ($1, 'x') RETURNING id")
        .bind(format!("{}@example.com", Uuid::new_v4()))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn asset(pool: &PgPool, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes, thumbhash)
         VALUES ($1, sha256($2::bytea), 'k', 'p.jpg', 'image/jpeg', 1, '\\x01') RETURNING id",
    )
    .bind(owner)
    .bind(Uuid::new_v4().as_bytes().to_vec())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A deterministic stream of numbers in -1..1.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32
    }
}

fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= n);
    v
}

/// A made-up "person": a random direction. Different seeds are nearly orthogonal in 128 dimensions.
fn identity(seed: u64) -> Vec<f32> {
    identity_in(seed, DIM)
}

fn identity_in(seed: u64, dim: usize) -> Vec<f32> {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    unit((0..dim).map(|_| r.next()).collect())
}

/// A photo of `who`: the direction plus some noise (two such faces are about 0.85 alike, a stranger's about 0).
fn shot(who: &[f32], seed: u64) -> Vec<f32> {
    let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
    let noise = unit((0..who.len()).map(|_| r.next()).collect());
    unit(who.iter().zip(&noise).map(|(a, n)| a + 0.4 * n).collect())
}

fn nf(bbox: [f32; 4], embedding: Option<Vec<f32>>) -> NewFace {
    NewFace {
        bbox,
        landmarks: [0.1, 0.2, 0.3, 0.2, 0.2, 0.3, 0.12, 0.4, 0.28, 0.4],
        score: 0.9,
        embedding,
    }
}

const B1: [f32; 4] = [0.1, 0.1, 0.2, 0.2];
const B2: [f32; 4] = [0.6, 0.1, 0.2, 0.2];

async fn store(pool: &PgPool, asset: Uuid, faces: &[NewFace]) {
    assert!(faces::store(pool, asset, MODEL, VERSION, faces).await.unwrap());
}

/// A new photo of `owner` with one fingerprinted face.
async fn photo_with(pool: &PgPool, owner: Uuid, e: Vec<f32>) -> (Uuid, Uuid) {
    let a = asset(pool, owner).await;
    store(pool, a, &[nf(B1, Some(e))]).await;
    (a, face_of(pool, a, 0).await)
}

async fn face_of(pool: &PgPool, asset: Uuid, idx: i16) -> Uuid {
    sqlx::query_scalar("SELECT id FROM faces WHERE asset_id = $1 AND model = $2 AND idx = $3")
        .bind(asset)
        .bind(MODEL)
        .bind(idx)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn person(pool: &PgPool, owner: Uuid, name: Option<&str>) -> Uuid {
    sqlx::query_scalar("INSERT INTO people (owner_id, name) VALUES ($1, $2) RETURNING id")
        .bind(owner)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn put(pool: &PgPool, face: Uuid, person: Uuid, by: &str) {
    sqlx::query("UPDATE faces SET person_id = $2, assigned_by = $3 WHERE id = $1")
        .bind(face)
        .bind(person)
        .bind(by)
        .execute(pool)
        .await
        .unwrap();
}

async fn reject(pool: &PgPool, face: Uuid, person: Uuid) {
    sqlx::query("INSERT INTO face_rejections (face_id, person_id) VALUES ($1, $2)")
        .bind(face)
        .bind(person)
        .execute(pool)
        .await
        .unwrap();
}

async fn who(pool: &PgPool, face: Uuid) -> (Option<Uuid>, String) {
    sqlx::query_as("SELECT person_id, assigned_by FROM faces WHERE id = $1")
        .bind(face)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ---- a new scan keeps what the owner decided ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_rescan_after_a_rotate_keeps_people_rejections_and_the_cover_even_though_the_faces_moved() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let (alpha, bravo) = (identity(1), identity(2));
    let a = asset(&t.pool, owner).await;
    store(
        &t.pool,
        a,
        &[nf(B1, Some(shot(&alpha, 10))), nf(B2, Some(shot(&bravo, 11)))],
    )
    .await;
    let (f0, f1) = (face_of(&t.pool, a, 0).await, face_of(&t.pool, a, 1).await);
    let (p_ann, p_bob) = (
        person(&t.pool, owner, Some("Person A")).await,
        person(&t.pool, owner, None).await,
    );
    put(&t.pool, f0, p_ann, "user").await;
    put(&t.pool, f1, p_bob, "auto").await;
    reject(&t.pool, f0, p_bob).await;
    sqlx::query("UPDATE people SET cover_face_id = $2 WHERE id = $1")
        .bind(p_ann)
        .bind(f0)
        .execute(&t.pool)
        .await
        .unwrap();

    // The photo is rotated: both faces are somewhere else and found in the other order, with a little different fingerprints.
    assert!(faces::forget_and_requeue(&t.pool, a, VERSION, true).await.unwrap());
    store(
        &t.pool,
        a,
        &[
            nf([0.3, 0.6, 0.2, 0.2], Some(shot(&bravo, 21))),
            nf([0.7, 0.7, 0.2, 0.2], Some(shot(&alpha, 20))),
        ],
    )
    .await;
    let (n0, n1) = (face_of(&t.pool, a, 0).await, face_of(&t.pool, a, 1).await);
    assert_eq!(who(&t.pool, n0).await, (Some(p_bob), "auto".to_string()));
    assert_eq!(who(&t.pool, n1).await, (Some(p_ann), "user".to_string()));
    let rej: Vec<(Uuid, Uuid)> = sqlx::query_as("SELECT face_id, person_id FROM face_rejections")
        .fetch_all(&t.pool)
        .await
        .unwrap();
    assert_eq!(rej, vec![(n1, p_bob)], "the rejection followed its face");
    let cover: Option<Uuid> = sqlx::query_scalar("SELECT cover_face_id FROM people WHERE id = $1")
        .bind(p_ann)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(cover, Some(n1));
    // A request to group was made.
    assert!(
        count(
            &t.pool,
            "SELECT count(*) FROM people_runs WHERE requested_at IS NOT NULL"
        )
        .await
            == 1
    );
    t.teardown().await;
}

#[tokio::test]
async fn a_rescan_keeps_decisions_for_faces_without_a_fingerprint_by_their_box_and_drops_those_that_vanished() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner).await;
    store(&t.pool, a, &[nf(B1, None), nf(B2, Some(shot(&identity(3), 1)))]).await;
    let (small, big) = (face_of(&t.pool, a, 0).await, face_of(&t.pool, a, 1).await);
    let p = person(&t.pool, owner, Some("Person B")).await;
    put(&t.pool, small, p, "user").await;
    put(&t.pool, big, p, "user").await;
    // A new version of the model: the small face is where it was, the other one is gone.
    faces::store(&t.pool, a, MODEL, VERSION + 1, &[nf([0.11, 0.1, 0.2, 0.2], None)])
        .await
        .unwrap();
    let n = face_of(&t.pool, a, 0).await;
    assert_eq!(who(&t.pool, n).await, (Some(p), "user".to_string()));
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 1);
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people").await,
        1,
        "the person is not deleted with its face"
    );
    t.teardown().await;
}

#[tokio::test]
async fn a_new_model_takes_over_the_decisions_by_box_and_the_old_rows_give_them_up() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner).await;
    // The earlier model's faces; its fingerprints mean nothing next to the new model's.
    faces::store(&t.pool, a, "an-older-model", 1, &[nf(B1, Some(shot(&identity(4), 1)))])
        .await
        .unwrap();
    let old: Uuid = sqlx::query_scalar("SELECT id FROM faces WHERE model = 'an-older-model'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let p = person(&t.pool, owner, Some("Person C")).await;
    put(&t.pool, old, p, "user").await;
    reject(&t.pool, old, person(&t.pool, owner, None).await).await;
    store(&t.pool, a, &[nf([0.1, 0.12, 0.2, 0.2], Some(shot(&identity(5), 1)))]).await;
    let new = face_of(&t.pool, a, 0).await;
    assert_eq!(who(&t.pool, new).await, (Some(p), "user".to_string()));
    assert_eq!(who(&t.pool, old).await.0, None, "the person is counted once");
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_rejections").await, 1);
    // The sweep's pruning of the older model's rows loses nothing.
    faces::prune_superseded(&t.pool, MODEL, VERSION).await.unwrap();
    assert_eq!(who(&t.pool, new).await.0, Some(p));
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_rejections").await, 1);
    t.teardown().await;
}

#[tokio::test]
async fn forgetting_after_an_edit_keeps_only_what_the_owner_decided_and_a_scan_without_it_loses_no_person() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner).await;
    store(
        &t.pool,
        a,
        &[nf(B1, Some(shot(&identity(6), 1))), nf(B2, Some(shot(&identity(7), 1)))],
    )
    .await;
    let kept = face_of(&t.pool, a, 0).await;
    let p = person(&t.pool, owner, Some("Person D")).await;
    put(&t.pool, kept, p, "user").await;
    assert!(faces::forget_and_requeue(&t.pool, a, VERSION, false).await.unwrap());
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM faces").await,
        1,
        "the undecided face is forgotten"
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_scans").await, 0);
    // The new picture has no face the old ones match: the person stays (named people are never deleted), without faces.
    store(&t.pool, a, &[]).await;
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 0);
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people WHERE name = 'Person D'").await,
        1
    );
    t.teardown().await;
}

// ---- switching the recognizer -------------------------------------------------------------------------------------------------

/// What the owner sees of one face: where it is in its photo, whom it is in and who decided, whether it is marked not a face, whom it is
/// rejected from and whether it is somebody's chosen cover. Faces are told apart by `(photo, idx)`, not by id: a rescan makes new rows.
#[derive(Debug, PartialEq)]
struct Seen {
    photo: Uuid,
    idx: i16,
    person: Option<Uuid>,
    by: String,
    not_face: bool,
    rejected: Vec<Uuid>,
    cover: bool,
}

/// The owner's view of every face, from the rows the assets service reads: those of the model that scanned the photo last, the
/// `current` one once it has (`of_photo`), and the people's counts as the People page counts them (a face with a scan of its model).
async fn seen(pool: &PgPool, current: &Model) -> (Vec<Seen>, Vec<(Uuid, i64)>) {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(Uuid, i16, Option<Uuid>, String, bool, bool, Uuid)> = sqlx::query_as(
        "SELECT f.asset_id, f.idx, f.person_id, f.assigned_by, f.not_face,
                EXISTS (SELECT 1 FROM people p WHERE p.cover_face_id = f.id), f.id
         FROM faces f
         WHERE f.model = (SELECT s.model FROM face_scans s WHERE s.asset_id = f.asset_id ORDER BY (s.model = $1) DESC, s.scanned_at DESC LIMIT 1)
         ORDER BY f.asset_id, f.idx",
    )
    .bind(current.name)
    .fetch_all(pool)
    .await
    .unwrap();
    let mut faces = Vec::new();
    for (photo, idx, person, by, not_face, cover, id) in rows {
        let rejected =
            sqlx::query_scalar("SELECT person_id FROM face_rejections WHERE face_id = $1 ORDER BY person_id")
                .bind(id)
                .fetch_all(pool)
                .await
                .unwrap();
        faces.push(Seen {
            photo,
            idx,
            person,
            by,
            not_face,
            rejected,
            cover,
        });
    }
    let counts = sqlx::query_as(
        "SELECT person_id, count(*) FROM faces f WHERE person_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
         GROUP BY person_id ORDER BY person_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    (faces, counts)
}

/// A photo of the library: who is in it, and the poster behind them that the detector also finds (a second face of nobody).
struct Photo {
    id: Uuid,
    who: u64,
    poster: bool,
    seed: u64,
}

/// The same people look different to each model, in its own number of dimensions: the same identities and shots, each in its model's space.
async fn scan(pool: &PgPool, m: &Model, p: &Photo) {
    let mut found = vec![nf(
        [0.10, 0.10, 0.2, 0.2],
        Some(shot(&identity_in(100 + p.who, m.dim), p.seed)),
    )];
    if p.poster {
        found.push(nf([0.60, 0.10, 0.2, 0.2], Some(shot(&identity_in(999, m.dim), 5))));
    }
    assert!(faces::store(pool, p.id, m.name, VERSION, &found).await.unwrap());
}

async fn face_in(pool: &PgPool, asset: Uuid, m: &Model, idx: i16) -> Uuid {
    sqlx::query_scalar("SELECT id FROM faces WHERE asset_id = $1 AND model = $2 AND idx = $3")
        .bind(asset)
        .bind(m.name)
        .bind(idx)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What the sweep does for a model: everything it has not scanned is queued; scan it all (or `only` the first photos), and when
/// nothing is missing any more, drop the rows of the other models.
async fn sweep(pool: &PgPool, m: &Model, photos: &[Photo], only: usize, baseline: &(Vec<Seen>, Vec<(Uuid, i64)>)) {
    let missing = faces::missing_count(pool, m.name, VERSION).await.unwrap();
    faces::enqueue_missing(pool, m.name, VERSION).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM jobs j WHERE j.kind = 'faces' AND j.state = 'queued'
               AND NOT EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = j.asset_id AND s.model = $1)",
        )
        .bind(m.name)
        .fetch_one(pool)
        .await
        .unwrap(),
        missing,
        "a job for every photo this model has not scanned"
    );
    let mut done = 0;
    for p in photos {
        let has: i64 = sqlx::query_scalar("SELECT count(*) FROM face_scans WHERE asset_id = $1 AND model = $2")
            .bind(p.id)
            .bind(m.name)
            .fetch_one(pool)
            .await
            .unwrap();
        if has > 0 {
            continue;
        }
        if done == only {
            break;
        }
        scan(pool, m, p).await;
        sqlx::query("UPDATE jobs SET state = 'done', finished_at = now() WHERE kind = 'faces' AND asset_id = $1")
            .bind(p.id)
            .execute(pool)
            .await
            .unwrap();
        done += 1;
        // Whatever has been scanned so far, the owner sees the same library, and the People page counts the same.
        assert_eq!(&seen(pool, m).await, baseline, "after {done} photos of {}", m.setting);
    }
    if faces::missing_count(pool, m.name, VERSION).await.unwrap() == 0 {
        faces::prune_superseded(pool, m.name, VERSION).await.unwrap();
        assert_eq!(&seen(pool, m).await, baseline, "after pruning, {}", m.setting);
    }
}

#[tokio::test]
async fn switching_the_recognizer_keeps_every_decision_and_switching_back_half_way_loses_none() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let (sf, mbf, r50) = (&faces::SFACE, &faces::ARCFACE_MBF, &faces::ARCFACE_R50);
    assert_eq!((sf.dim, mbf.dim, r50.dim), (128, 512, 512));
    // Five photos of Alpha and four of Bravo; a poster behind Alpha in the first and behind Bravo in the sixth.
    let mut photos = Vec::new();
    for i in 0..9u64 {
        photos.push(Photo {
            id: asset(&t.pool, owner).await,
            who: u64::from(i >= 5),
            poster: i == 0 || i == 5,
            seed: 40 + i,
        });
    }
    for p in &photos {
        scan(&t.pool, sf, p).await;
    }
    let r = people::run(&t.pool, owner, sf).await.unwrap();
    assert_eq!((r.created, r.grouped), (2, 9), "{r:?}");

    // The owner works: names one person, moves a face into a person of their own making, says "not them" about a face, picks a cover, and
    // marks a poster as not a face.
    let (p_alpha, p_bravo) = (
        who(&t.pool, face_in(&t.pool, photos[0].id, sf, 0).await)
            .await
            .0
            .unwrap(),
        who(&t.pool, face_in(&t.pool, photos[5].id, sf, 0).await)
            .await
            .0
            .unwrap(),
    );
    assert_ne!(p_alpha, p_bravo);
    sqlx::query("UPDATE people SET name = 'Person A' WHERE id = $1")
        .bind(p_alpha)
        .execute(&t.pool)
        .await
        .unwrap();
    let p_cy = person(&t.pool, owner, Some("Person C")).await;
    put(&t.pool, face_in(&t.pool, photos[8].id, sf, 0).await, p_cy, "user").await;
    reject(&t.pool, face_in(&t.pool, photos[1].id, sf, 0).await, p_bravo).await;
    sqlx::query("UPDATE people SET cover_face_id = $2 WHERE id = $1")
        .bind(p_alpha)
        .bind(face_in(&t.pool, photos[2].id, sf, 0).await)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE faces SET not_face = true WHERE id = $1")
        .bind(face_in(&t.pool, photos[0].id, sf, 1).await)
        .execute(&t.pool)
        .await
        .unwrap();
    let baseline = seen(&t.pool, sf).await;
    assert_eq!(baseline.0.len(), 11);
    assert_eq!(baseline.1.len(), 3, "{:?}", baseline.1);
    assert!(baseline.0.iter().any(|f| f.by == "user" && f.person == Some(p_cy)));
    assert!(baseline.0.iter().any(|f| f.not_face));
    assert!(baseline.0.iter().any(|f| f.cover));
    assert!(baseline.0.iter().any(|f| !f.rejected.is_empty()));

    // A switch that is taken back before the library is covered: MobileFaceNet scans four photos (the decisions move to its rows), then the
    // owner sets SFace again. SFace still has its rows and scan records of the other five, and must scan the four again, taking the
    // decisions back from the MobileFaceNet rows (and not from its own stale rows of the same photos, which have none).
    sweep(&t.pool, mbf, &photos, 4, &baseline).await;
    assert_eq!(faces::missing_count(&t.pool, sf.name, VERSION).await.unwrap(), 4);
    sweep(&t.pool, sf, &photos, 99, &baseline).await;
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM faces WHERE model <> 'yunet2026may-sface2021dec'"
        )
        .await,
        0
    );

    // SFace to MobileFaceNet: the sweep queues every photo, and as they are scanned, one by one, the owner sees the same people, names,
    // decisions and covers all the way through (`sweep` checks after each photo), also while the grouping run goes on in the middle of it.
    sweep(&t.pool, mbf, &photos, 5, &baseline).await;
    let r = people::run(&t.pool, owner, mbf).await.unwrap();
    assert_eq!((r.assigned, r.created), (0, 0), "{r:?}");
    assert_eq!(seen(&t.pool, mbf).await, baseline);
    sweep(&t.pool, mbf, &photos, 99, &baseline).await;
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM faces WHERE model <> 'yunet2026may-arcface-mbf-w600k'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM face_scans WHERE model <> 'yunet2026may-arcface-mbf-w600k'"
        )
        .await,
        0
    );
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people").await,
        3,
        "nobody was added or lost"
    );
    let r = people::run(&t.pool, owner, mbf).await.unwrap();
    assert_eq!((r.assigned, r.created), (0, 0), "{r:?}");
    assert_eq!(seen(&t.pool, mbf).await, baseline);
    // The new model's index is the one its queries use.
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM faces WHERE model = 'yunet2026may-arcface-mbf-w600k' AND vector_dims(embedding) = 512"
        )
        .await,
        11
    );

    // The owner changes their mind half way: ResNet-50 is scanned for four photos, then they go back to SFace. The four have their
    // decisions in ResNet rows and a stale, decision-less SFace row from before; the sweep must scan them again, and the decisions must come back.
    sweep(&t.pool, r50, &photos, 4, &baseline).await;
    assert_eq!(
        faces::missing_count(&t.pool, sf.name, VERSION).await.unwrap(),
        9,
        "nothing is scanned by SFace after the first switch"
    );
    sweep(&t.pool, sf, &photos, 99, &baseline).await;
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM faces WHERE model <> 'yunet2026may-sface2021dec'"
        )
        .await,
        0
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM people").await, 3);
    let r = people::run(&t.pool, owner, sf).await.unwrap();
    assert_eq!((r.assigned, r.created), (0, 0), "{r:?}");
    assert_eq!(seen(&t.pool, sf).await, baseline, "back where it started");
    t.teardown().await;
}

// ---- grouping ---------------------------------------------------------------------------------------------------------------

/// `n` photos of `who` for `owner`, returning the faces.
async fn photos_of(pool: &PgPool, owner: Uuid, who: &[f32], n: u64, seed: u64) -> Vec<Uuid> {
    let mut out = Vec::new();
    for i in 0..n {
        out.push(photo_with(pool, owner, shot(who, seed * 100 + i)).await.1);
    }
    out
}

#[tokio::test]
async fn unassigned_faces_become_people_only_when_there_are_enough_of_them() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let (alpha, bravo, cy) = (identity(10), identity(11), identity(12));
    let a = photos_of(&t.pool, owner, &alpha, 4, 1).await;
    let b = photos_of(&t.pool, owner, &bravo, 3, 2).await;
    let c = photos_of(&t.pool, owner, &cy, 2, 3).await;
    // A face too small for a fingerprint is never grouped, and a lone stranger stays alone.
    let (_, tiny) = {
        let x = asset(&t.pool, owner).await;
        store(&t.pool, x, &[nf(B1, None)]).await;
        (x, face_of(&t.pool, x, 0).await)
    };
    let lone = photo_with(&t.pool, owner, identity(13)).await.1;

    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.assigned, r.created, r.grouped), (0, 2, 7));
    let group_of = |f: Uuid| {
        let pool = t.pool.clone();
        async move { who(&pool, f).await }
    };
    let pa = group_of(a[0]).await;
    assert!(pa.0.is_some() && pa.1 == "auto");
    for f in &a {
        assert_eq!(group_of(*f).await.0, pa.0);
    }
    let pb = group_of(b[0]).await.0;
    assert!(pb.is_some() && pb != pa.0);
    for f in &b {
        assert_eq!(group_of(*f).await.0, pb);
    }
    for f in c.iter().chain([&tiny, &lone]) {
        assert_eq!(group_of(*f).await.0, None, "too few, too small or alone: wait");
    }
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people WHERE name IS NULL AND NOT hidden").await,
        2
    );

    // A third photo of the third person makes three: the next run groups them. Nothing else moves.
    let c3 = photo_with(&t.pool, owner, shot(&cy, 999)).await.1;
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.assigned, r.created), (0, 1));
    let pc = who(&t.pool, c3).await.0;
    assert!(pc.is_some());
    for f in &c {
        assert_eq!(who(&t.pool, *f).await.0, pc);
    }
    assert_eq!(who(&t.pool, a[0]).await.0, pa.0);
    // Running again changes nothing.
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.assigned, r.created, r.grouped), (0, 0, 0));
    t.teardown().await;
}

#[tokio::test]
async fn a_new_face_joins_the_person_it_looks_like_unless_it_was_rejected_from_them_or_two_people_look_alike() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let (alpha, bravo) = (identity(20), identity(21));
    let pa = person(&t.pool, owner, Some("Person E")).await;
    let pb = person(&t.pool, owner, None).await;
    for f in photos_of(&t.pool, owner, &alpha, 3, 1).await {
        put(&t.pool, f, pa, "user").await;
    }
    for f in photos_of(&t.pool, owner, &bravo, 3, 2).await {
        put(&t.pool, f, pb, "auto").await;
    }
    let new_ann = photo_with(&t.pool, owner, shot(&alpha, 500)).await.1;
    let rejected_alpha = photo_with(&t.pool, owner, shot(&alpha, 501)).await.1;
    reject(&t.pool, rejected_alpha, pa).await;
    let stranger = photo_with(&t.pool, owner, identity(22)).await.1;
    // Halfway between Alpha and Bravo: two people alike, so neither.
    let between = photo_with(
        &t.pool,
        owner,
        unit(alpha.iter().zip(&bravo).map(|(a, b)| a + b).collect()),
    )
    .await
    .1;

    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!(r.assigned, 1);
    assert_eq!(who(&t.pool, new_ann).await, (Some(pa), "auto".to_string()));
    assert_eq!(
        who(&t.pool, rejected_alpha).await.0,
        None,
        "never to a person it was rejected from"
    );
    assert_eq!(who(&t.pool, stranger).await.0, None);
    assert_eq!(who(&t.pool, between).await.0, None, "look-alikes are left alone");
    t.teardown().await;
}

#[tokio::test]
async fn decisions_of_the_owner_win_and_other_owners_are_invisible() {
    let Some(t) = TestDb::new().await else { return };
    let (me, other) = (user(&t.pool).await, user(&t.pool).await);
    let alpha = identity(30);
    // Mine: three faces of one look, put by me in a person named for someone else's face.
    let mine = photos_of(&t.pool, me, &alpha, 3, 1).await;
    let wrong_person = person(&t.pool, me, Some("Person F")).await;
    put(&t.pool, mine[0], wrong_person, "user").await;
    // Another owner has people of the same look: nothing crosses.
    let theirs = photos_of(&t.pool, other, &alpha, 4, 2).await;
    let their_person = person(&t.pool, other, None).await;
    for f in &theirs[..3] {
        put(&t.pool, *f, their_person, "auto").await;
    }
    let r = people::run(&t.pool, me, &faces::SFACE).await.unwrap();
    // The two other faces of mine are the same look as the user's choice, so they join it, one by one; the user's face stays.
    assert_eq!(r.assigned, 2);
    assert_eq!(who(&t.pool, mine[0]).await, (Some(wrong_person), "user".to_string()));
    for f in &mine[1..] {
        assert_eq!(who(&t.pool, *f).await.0, Some(wrong_person));
    }
    assert_eq!(
        who(&t.pool, theirs[3]).await.0,
        None,
        "another owner's face was not touched by my run"
    );
    // The other owner's run assigns their last face to their person, not mine.
    people::run(&t.pool, other, &faces::SFACE).await.unwrap();
    assert_eq!(who(&t.pool, theirs[3]).await.0, Some(their_person));
    // An unnamed person that lost every face goes at the next run, a named one stays.
    let ghost = person(&t.pool, me, None).await;
    let named = person(&t.pool, me, Some("Person G")).await;
    people::run(&t.pool, me, &faces::SFACE).await.unwrap();
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM people WHERE owner_id = $1")
        .bind(me)
        .fetch_all(&t.pool)
        .await
        .unwrap();
    assert!(!left.contains(&ghost) && left.contains(&named) && left.contains(&wrong_person));
    t.teardown().await;
}

#[tokio::test]
async fn faces_of_one_photo_are_never_grouped_as_one_person() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(40);
    // Twins in every photo: the same look twice in each of three photos.
    for i in 0..3 {
        let a = asset(&t.pool, owner).await;
        store(
            &t.pool,
            a,
            &[nf(B1, Some(shot(&alpha, 600 + i))), nf(B2, Some(shot(&alpha, 700 + i)))],
        )
        .await;
    }
    people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    // Each photo's two faces end up in different groups, or in none; never together.
    let together = count(
        &t.pool,
        "SELECT count(*) FROM faces a JOIN faces b ON a.asset_id = b.asset_id AND a.id < b.id
         WHERE a.person_id IS NOT NULL AND a.person_id = b.person_id",
    )
    .await;
    assert_eq!(together, 0);
    t.teardown().await;
}

#[tokio::test]
async fn a_group_next_to_one_known_person_joins_them_instead_of_making_a_duplicate() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(50);
    let p = person(&t.pool, owner, Some("Person H")).await;
    for f in photos_of(&t.pool, owner, &alpha, 3, 1).await {
        put(&t.pool, f, p, "user").await;
    }
    // Faces of her at an angle: each a little too far from any single known face to join alone (below the assign threshold), but
    // alike among themselves and, as a group, near enough the centre of the person. (Built as alpha plus a shared direction.)
    let mut r = Rng(77);
    let tilt = unit((0..DIM).map(|_| r.next()).collect());
    let angled = |s: u64| shot(&unit(alpha.iter().zip(&tilt).map(|(a, t)| a + 1.3 * t).collect()), s);
    let mut tilted = Vec::new();
    for s in 1..=3 {
        tilted.push(photo_with(&t.pool, owner, angled(s)).await.1);
    }
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    // However they got there, they are Person H's, and no second person was made for the same look.
    assert_eq!((r.created, r.assigned + r.grouped), (0, 3));
    for f in &tilted {
        assert_eq!(who(&t.pool, *f).await, (Some(p), "auto".to_string()));
    }
    assert_eq!(count(&t.pool, "SELECT count(*) FROM people").await, 1);
    t.teardown().await;
}

// ---- one person, one face per photo -----------------------------------------------------------------------------------------

/// A face of `who` that is clearly her but looser than a `shot`: about 0.7 alike to one (above every model's assign threshold), so next
/// to a `shot` of the same photo it is the less similar of two candidates.
fn loose(who: &[f32], seed: u64) -> Vec<f32> {
    let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
    let noise = unit((0..who.len()).map(|_| r.next()).collect());
    unit(who.iter().zip(&noise).map(|(a, n)| a + 0.8 * n).collect())
}

/// A named person with three photos of `who` that the owner put in (`user`).
async fn known(pool: &PgPool, owner: Uuid, who: &[f32], seed: u64) -> Uuid {
    let p = person(pool, owner, Some("Person K")).await;
    for f in photos_of(pool, owner, who, 3, seed).await {
        put(pool, f, p, "user").await;
    }
    p
}

/// A photo with a face for each of `es`, returning the asset and the faces in order.
async fn photo_of_many(pool: &PgPool, owner: Uuid, es: Vec<Vec<f32>>) -> (Uuid, Vec<Uuid>) {
    let a = asset(pool, owner).await;
    let boxes = [B1, B2, [0.3, 0.6, 0.2, 0.2]];
    let new: Vec<NewFace> = es.into_iter().enumerate().map(|(i, e)| nf(boxes[i], Some(e))).collect();
    store(pool, a, &new).await;
    let mut out = Vec::new();
    for i in 0..new.len() {
        out.push(face_of(pool, a, i as i16).await);
    }
    (a, out)
}

async fn in_photo(pool: &PgPool, asset: Uuid, person: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM faces WHERE asset_id = $1 AND person_id = $2")
        .bind(asset)
        .bind(person)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_face_never_joins_a_person_who_has_another_face_in_its_photo_and_of_two_candidates_the_closer_joins() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(110);
    let p = known(&t.pool, owner, &alpha, 1).await;
    // A photo where she already is (put by the worker, as it would be): a second face just like her stays out.
    let (x, xf) = photo_of_many(&t.pool, owner, vec![shot(&alpha, 900), shot(&alpha, 901)]).await;
    put(&t.pool, xf[0], p, "auto").await;
    // A photo with two candidates of hers: the closer joins, the looser one waits.
    let (y, yf) = photo_of_many(&t.pool, owner, vec![loose(&alpha, 902), shot(&alpha, 903)]).await;
    // And an ordinary new photo of her still joins.
    let (_, ok) = photo_with(&t.pool, owner, shot(&alpha, 904)).await;

    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.assigned, r.repaired), (2, 0));
    assert_eq!(
        who(&t.pool, xf[1]).await.0,
        None,
        "she already has a face in this photo"
    );
    assert_eq!(
        who(&t.pool, yf[1]).await,
        (Some(p), "auto".to_string()),
        "the closer one"
    );
    assert_eq!(who(&t.pool, yf[0]).await.0, None, "the looser one waits");
    assert_eq!(who(&t.pool, ok).await.0, Some(p));
    // The loose one does not join at a later run either: she has a face in its photo now.
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.assigned, r.grouped, r.repaired), (0, 0, 0));
    for (a, n) in [(x, 1), (y, 1)] {
        assert_eq!(in_photo(&t.pool, a, p).await, n);
    }
    t.teardown().await;
}

/// Three faces of her at an angle: each too far from any single known face to join alone, alike among themselves, near the centre as a
/// group (see `a_group_next_to_one_known_person_joins_them_instead_of_making_a_duplicate`).
fn angled(alpha: &[f32], tilt: &[f32], by: f32, s: u64) -> Vec<f32> {
    shot(&unit(alpha.iter().zip(tilt).map(|(a, t)| a + by * t).collect()), s)
}

fn tilt(seed: u64) -> Vec<f32> {
    let mut r = Rng(seed);
    unit((0..DIM).map(|_| r.next()).collect())
}

#[tokio::test]
async fn a_group_joining_a_person_leaves_out_the_faces_of_photos_she_is_already_in() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(120);
    let p = known(&t.pool, owner, &alpha, 1).await;
    let tl = tilt(121);
    // One of the three tilted photos is also a photo where she is already (a plain face of hers beside the tilted one).
    let (x, xf) = photo_of_many(&t.pool, owner, vec![angled(&alpha, &tl, 1.3, 1), shot(&alpha, 950)]).await;
    put(&t.pool, xf[1], p, "auto").await;
    let a = photo_with(&t.pool, owner, angled(&alpha, &tl, 1.3, 2)).await.1;
    let b = photo_with(&t.pool, owner, angled(&alpha, &tl, 1.3, 3)).await.1;
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.created, r.assigned + r.grouped), (0, 2), "{r:?}");
    assert_eq!(who(&t.pool, xf[0]).await.0, None);
    for f in [a, b] {
        assert_eq!(who(&t.pool, f).await, (Some(p), "auto".to_string()));
    }
    assert_eq!(in_photo(&t.pool, x, p).await, 1);
    t.teardown().await;
}

#[tokio::test]
async fn two_groups_that_share_a_photo_do_not_both_put_a_face_of_it_in_the_same_person() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(130);
    let p = known(&t.pool, owner, &alpha, 1).await;
    let (t1, t2) = (tilt(131), tilt(132));
    // One photo holds a face of each of two groups (each at its own angle); the second face is the more tilted one, so the first is the closer to her.
    let (x, xf) = photo_of_many(
        &t.pool,
        owner,
        vec![angled(&alpha, &t1, 1.1, 1), angled(&alpha, &t2, 1.3, 2)],
    )
    .await;
    let g1 = [
        photo_with(&t.pool, owner, angled(&alpha, &t1, 1.1, 3)).await.1,
        photo_with(&t.pool, owner, angled(&alpha, &t1, 1.1, 4)).await.1,
    ];
    let g2 = [
        photo_with(&t.pool, owner, angled(&alpha, &t2, 1.1, 5)).await.1,
        photo_with(&t.pool, owner, angled(&alpha, &t2, 1.1, 6)).await.1,
    ];
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.created, r.assigned + r.grouped), (0, 5), "{r:?}");
    assert_eq!(in_photo(&t.pool, x, p).await, 1);
    assert_eq!(
        who(&t.pool, xf[0]).await.0,
        Some(p),
        "the milder angle is closer to her"
    );
    assert_eq!(who(&t.pool, xf[1]).await.0, None);
    for f in g1.iter().chain(&g2) {
        assert_eq!(who(&t.pool, *f).await.0, Some(p));
    }
    t.teardown().await;
}

#[tokio::test]
async fn suggestions_and_pending_counts_skip_faces_of_photos_the_person_is_already_in() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(140);
    let p = known(&t.pool, owner, &alpha, 1).await;
    let (_, ok) = photo_with(&t.pool, owner, shot(&alpha, 960)).await;
    // The same look in a photo where she already is (set by the owner or the worker alike).
    let (_, tw) = photo_of_many(&t.pool, owner, vec![shot(&alpha, 961), shot(&alpha, 962)]).await;
    put(&t.pool, tw[0], p, "user").await;

    let s = people::suggestions(&t.pool, &faces::SFACE, owner, p, false, 10)
        .await
        .unwrap();
    assert_eq!(s.iter().map(|s| s.face_id).collect::<Vec<_>>(), vec![ok]);
    let c = people::pending_counts(&t.pool, &faces::SFACE, owner, None, false)
        .await
        .unwrap();
    assert_eq!(c.get(&p), Some(&1));
    let c = people::pending_counts(&t.pool, &faces::SFACE, owner, Some(p), false)
        .await
        .unwrap();
    assert_eq!(c.get(&p), Some(&1));
    // Someone else's person in that photo does not hide it.
    let q = person(&t.pool, owner, Some("Person L")).await;
    let qs = photos_of(&t.pool, owner, &identity(141), 3, 3).await;
    for f in &qs {
        put(&t.pool, *f, q, "user").await;
    }
    let (_, other) = photo_of_many(&t.pool, owner, vec![shot(&identity(141), 970), shot(&alpha, 971)]).await;
    put(&t.pool, other[0], q, "user").await;
    let s = people::suggestions(&t.pool, &faces::SFACE, owner, p, false, 10)
        .await
        .unwrap();
    assert_eq!(s.len(), 2);
    t.teardown().await;
}

#[tokio::test]
async fn two_automatic_faces_of_one_person_in_one_photo_are_repaired_to_the_closer_one_without_a_rejection() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(150);
    let p = known(&t.pool, owner, &alpha, 1).await;
    let (x, xf) = photo_of_many(&t.pool, owner, vec![loose(&alpha, 980), shot(&alpha, 981)]).await;
    put(&t.pool, xf[0], p, "auto").await;
    put(&t.pool, xf[1], p, "auto").await;
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!(r.repaired, 1);
    assert_eq!(
        who(&t.pool, xf[1]).await,
        (Some(p), "auto".to_string()),
        "the one closer to the rest of her"
    );
    assert_eq!(who(&t.pool, xf[0]).await.0, None);
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_rejections").await, 0);
    assert_eq!(in_photo(&t.pool, x, p).await, 1);
    // It does not come back, and nothing is repaired twice.
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.repaired, r.assigned, r.grouped), (0, 0, 0));
    assert_eq!(who(&t.pool, xf[0]).await.0, None);
    t.teardown().await;
}

#[tokio::test]
async fn a_face_the_owner_put_in_a_person_stays_and_the_automatic_twin_in_its_photo_goes() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(160);
    let p = known(&t.pool, owner, &alpha, 1).await;
    // The owner chose the looser face; the closer one was the worker's. The owner's stays.
    let (x, xf) = photo_of_many(&t.pool, owner, vec![loose(&alpha, 990), shot(&alpha, 991)]).await;
    put(&t.pool, xf[0], p, "user").await;
    put(&t.pool, xf[1], p, "auto").await;
    // Two automatic ones and an owner's: both automatic ones go.
    let (z, zf) = photo_of_many(
        &t.pool,
        owner,
        vec![shot(&alpha, 992), shot(&alpha, 993), loose(&alpha, 994)],
    )
    .await;
    put(&t.pool, zf[0], p, "auto").await;
    put(&t.pool, zf[1], p, "auto").await;
    put(&t.pool, zf[2], p, "user").await;
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!(r.repaired, 3);
    assert_eq!(who(&t.pool, xf[0]).await, (Some(p), "user".to_string()));
    assert_eq!(who(&t.pool, xf[1]).await.0, None);
    assert_eq!(who(&t.pool, zf[2]).await, (Some(p), "user".to_string()));
    assert_eq!((who(&t.pool, zf[0]).await.0, who(&t.pool, zf[1]).await.0), (None, None));
    assert_eq!((in_photo(&t.pool, x, p).await, in_photo(&t.pool, z, p).await), (1, 1));
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_rejections").await, 0);
    t.teardown().await;
}

#[tokio::test]
async fn two_faces_in_one_photo_that_the_owner_put_in_one_person_are_left_alone() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let alpha = identity(170);
    let p = known(&t.pool, owner, &alpha, 1).await;
    // A mirror: the owner says both are her.
    let (x, xf) = photo_of_many(&t.pool, owner, vec![shot(&alpha, 1000), loose(&alpha, 1001)]).await;
    put(&t.pool, xf[0], p, "user").await;
    put(&t.pool, xf[1], p, "user").await;
    let (_, third) = photo_of_many(
        &t.pool,
        owner,
        vec![shot(&alpha, 1002), shot(&alpha, 1003), shot(&alpha, 1004)],
    )
    .await;
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!(r.repaired, 0);
    assert_eq!(r.assigned, 1, "one face of the three-face photo, not all of them");
    assert_eq!(in_photo(&t.pool, x, p).await, 2);
    assert_eq!(who(&t.pool, xf[0]).await, (Some(p), "user".to_string()));
    assert_eq!(who(&t.pool, xf[1]).await, (Some(p), "user".to_string()));
    let mut joined = 0;
    for f in &third {
        joined += i32::from(who(&t.pool, *f).await.0 == Some(p));
    }
    assert_eq!(joined, 1);
    t.teardown().await;
}

#[tokio::test]
async fn one_face_per_photo_holds_for_every_recognizer() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    for m in faces::MODELS {
        let alpha = identity_in(180, m.dim);
        let mk = |seed: u64, noise: f32| {
            let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
            let n = unit((0..m.dim).map(|_| r.next()).collect());
            unit(alpha.iter().zip(&n).map(|(a, n)| a + noise * n).collect())
        };
        let put_photo = |es: Vec<Vec<f32>>| {
            let pool = t.pool.clone();
            async move {
                let a = asset(&pool, owner).await;
                let new: Vec<NewFace> = es
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| nf([0.1 + 0.25 * i as f32, 0.1, 0.2, 0.2], Some(e)))
                    .collect();
                assert!(faces::store(&pool, a, m.name, VERSION, &new).await.unwrap());
                let ids: Vec<Uuid> =
                    sqlx::query_scalar("SELECT id FROM faces WHERE asset_id = $1 AND model = $2 ORDER BY idx")
                        .bind(a)
                        .bind(m.name)
                        .fetch_all(&pool)
                        .await
                        .unwrap();
                (a, ids)
            }
        };
        let p = person(&t.pool, owner, Some("Person M")).await;
        for i in 0..3 {
            let (_, f) = put_photo(vec![mk(10 + i, 0.4)]).await;
            put(&t.pool, f[0], p, "user").await;
        }
        // A repair (two automatic ones; the closer stays), a join that is refused (she is in the photo) and a join that is taken.
        let (rx, rf) = put_photo(vec![mk(20, 0.8), mk(21, 0.4)]).await;
        put(&t.pool, rf[0], p, "auto").await;
        put(&t.pool, rf[1], p, "auto").await;
        let (jx, jf) = put_photo(vec![mk(22, 0.4), mk(23, 0.4)]).await;
        put(&t.pool, jf[0], p, "auto").await;
        let (_, ok) = put_photo(vec![mk(24, 0.4)]).await;
        let r = people::run(&t.pool, owner, m).await.unwrap();
        let name = m.name;
        assert_eq!((r.repaired, r.assigned), (1, 1), "{name}: {r:?}");
        assert_eq!(who(&t.pool, rf[1]).await.0, Some(p), "{name}");
        assert_eq!(who(&t.pool, rf[0]).await.0, None, "{name}");
        assert_eq!(who(&t.pool, jf[1]).await.0, None, "{name}");
        assert_eq!(who(&t.pool, ok[0]).await.0, Some(p), "{name}");
        assert_eq!(
            (in_photo(&t.pool, rx, p).await, in_photo(&t.pool, jx, p).await),
            (1, 1),
            "{name}"
        );
        // A photo where she is is out of the suggestions and the counts, in this model's queries.
        let (_, s) = put_photo(vec![mk(25, 0.4)]).await;
        let (_, tw) = put_photo(vec![mk(26, 0.4), mk(27, 0.4)]).await;
        put(&t.pool, tw[0], p, "user").await;
        let sug = people::suggestions(&t.pool, m, owner, p, false, 10).await.unwrap();
        assert_eq!(sug.iter().map(|s| s.face_id).collect::<Vec<_>>(), vec![s[0]], "{name}");
        let c = people::pending_counts(&t.pool, m, owner, None, false).await.unwrap();
        assert_eq!(c.get(&p), Some(&1), "{name}");
        // The next model's faces are another model's: start from nobody.
        sqlx::query("UPDATE faces SET person_id = NULL WHERE owner_id = $1")
            .bind(owner)
            .execute(&t.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM people WHERE owner_id = $1")
            .bind(owner)
            .execute(&t.pool)
            .await
            .unwrap();
    }
    t.teardown().await;
}

// ---- the queue of runs ------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_run_is_due_when_the_faces_have_stopped_arriving_and_none_is_queued() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let a = asset(&t.pool, owner).await;
    assert!(people::claim_due(&t.pool).await.unwrap().is_none());
    // Storing a face asks for a run, but not yet: the owner's faces may still be arriving.
    store(&t.pool, a, &[nf(B1, Some(shot(&identity(60), 1)))]).await;
    assert!(people::claim_due(&t.pool).await.unwrap().is_none());
    let age = |secs: i32| {
        let pool = t.pool.clone();
        async move {
            sqlx::query("UPDATE people_runs SET requested_at = now() - make_interval(secs => $1)")
                .bind(secs)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    age(people::QUIET_SECS as i32 + 5).await;
    // A scan still queued or running for one of the owner's photos holds it back.
    faces::enqueue_for_asset(&t.pool, a, VERSION).await.unwrap();
    assert!(people::claim_due(&t.pool).await.unwrap().is_none());
    let job = jobs::claim(&t.pool, jobs::KIND_FACES).await.unwrap().unwrap();
    assert!(people::claim_due(&t.pool).await.unwrap().is_none());
    jobs::complete(&t.pool, job.id).await.unwrap();
    let (claimed, answered) = people::claim_due(&t.pool).await.unwrap().expect("due");
    assert_eq!(claimed, owner);
    // Claimed once: nobody else gets it while it runs.
    assert!(people::claim_due(&t.pool).await.unwrap().is_none());
    // A request that comes in while it runs stays wanted after it finishes; one that does not is answered.
    people::request(&t.pool, owner).await.unwrap();
    people::finish(&t.pool, owner, answered, Ok(people::Report::default()))
        .await
        .unwrap();
    let wanted: bool = sqlx::query_scalar("SELECT requested_at IS NOT NULL FROM people_runs")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert!(wanted);
    age(people::QUIET_SECS as i32 + 5).await;
    let (_, answered) = people::claim_due(&t.pool).await.unwrap().expect("asked again");
    people::finish(&t.pool, owner, answered, Err("boom".into()))
        .await
        .unwrap();
    let (wanted, error): (bool, Option<String>) =
        sqlx::query_as("SELECT requested_at IS NOT NULL, error FROM people_runs")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert!(!wanted);
    assert_eq!(error.as_deref(), Some("boom"));
    t.teardown().await;
}

// ---- suggestions and the index ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn suggestions_are_the_unassigned_faces_near_a_person_never_the_ones_rejected_or_in_the_trash() {
    let Some(t) = TestDb::new().await else { return };
    let (owner, other) = (user(&t.pool).await, user(&t.pool).await);
    let alpha = identity(70);
    let p = person(&t.pool, owner, Some("Person I")).await;
    for f in photos_of(&t.pool, owner, &alpha, 3, 1).await {
        put(&t.pool, f, p, "user").await;
    }
    let (near_a, near) = photo_with(&t.pool, owner, shot(&alpha, 800)).await;
    let (_, rejected) = photo_with(&t.pool, owner, shot(&alpha, 801)).await;
    reject(&t.pool, rejected, p).await;
    let (trashed_a, _) = photo_with(&t.pool, owner, shot(&alpha, 802)).await;
    sqlx::query("UPDATE assets SET deleted_at = now() WHERE id = $1")
        .bind(trashed_a)
        .execute(&t.pool)
        .await
        .unwrap();
    let (hidden_a, _) = photo_with(&t.pool, owner, shot(&alpha, 803)).await;
    sqlx::query("UPDATE assets SET hidden = true WHERE id = $1")
        .bind(hidden_a)
        .execute(&t.pool)
        .await
        .unwrap();
    photo_with(&t.pool, owner, identity(71)).await;
    photo_with(&t.pool, other, shot(&alpha, 804)).await;

    let s = people::suggestions(&t.pool, &faces::SFACE, owner, p, false, 10)
        .await
        .unwrap();
    assert_eq!(
        s.iter().map(|s| (s.face_id, s.asset_id)).collect::<Vec<_>>(),
        vec![(near, near_a)]
    );
    assert!(s[0].similarity > 0.6 && s[0].bbox == B1);
    let unlocked = people::suggestions(&t.pool, &faces::SFACE, owner, p, true, 10)
        .await
        .unwrap();
    assert_eq!(
        unlocked.len(),
        2,
        "a hidden photo's face only with the Hidden view unlocked"
    );
    // A person without faces suggests nothing.
    let empty = person(&t.pool, owner, None).await;
    assert!(
        people::suggestions(&t.pool, &faces::SFACE, owner, empty, true, 10)
            .await
            .unwrap()
            .is_empty()
    );
    t.teardown().await;
}

async fn not_a_face(pool: &PgPool, face: Uuid) {
    sqlx::query("UPDATE faces SET person_id = NULL, not_face = true WHERE id = $1")
        .bind(face)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_detection_marked_not_a_face_is_never_grouped_joined_or_suggested() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let (alpha, bravo) = (identity(90), identity(91));
    // Alpha has four photos, one of them a false detection: three real faces still make a person, and the false one stays out of it.
    let a = photos_of(&t.pool, owner, &alpha, 4, 1).await;
    not_a_face(&t.pool, a[0]).await;
    // Bravo has three, one false: two real faces are too few for a person.
    let b = photos_of(&t.pool, owner, &bravo, 3, 2).await;
    not_a_face(&t.pool, b[0]).await;

    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!((r.looked_at, r.created, r.grouped), (5, 1, 3));
    assert_eq!(who(&t.pool, a[0]).await.0, None);
    let pa = who(&t.pool, a[1]).await.0;
    assert!(pa.is_some());
    for f in &a[1..] {
        assert_eq!(who(&t.pool, *f).await.0, pa);
    }
    for f in &b {
        assert_eq!(who(&t.pool, *f).await.0, None);
    }
    assert_eq!(
        r.left, 2,
        "Bravo's two real faces are left; the false detections are not counted"
    );

    // A new face of Alpha joins; a marked one of Alpha does not, and is not suggested either.
    let joined = photo_with(&t.pool, owner, shot(&alpha, 700)).await.1;
    let (_, marked) = photo_with(&t.pool, owner, shot(&alpha, 701)).await;
    not_a_face(&t.pool, marked).await;
    let (_, open) = photo_with(&t.pool, owner, shot(&alpha, 702)).await;
    let suggested = people::suggestions(&t.pool, &faces::SFACE, owner, pa.unwrap(), false, 10)
        .await
        .unwrap();
    let mut got: Vec<Uuid> = suggested.iter().map(|s| s.face_id).collect();
    got.sort();
    let mut want = vec![joined, open];
    want.sort();
    assert_eq!(got, want, "the marked face is not suggested");
    assert!(
        suggested
            .iter()
            .all(|s| s.face_id != marked && s.face_id != a[0] && s.face_id != b[0])
    );
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    assert_eq!(r.assigned, 2);
    assert_eq!(who(&t.pool, joined).await.0, pa);
    assert_eq!(who(&t.pool, open).await.0, pa);
    assert_eq!(who(&t.pool, marked).await.0, None);
    assert_eq!(
        count(
            &t.pool,
            "SELECT count(*) FROM faces WHERE person_id IS NULL AND NOT not_face AND embedding IS NOT NULL"
        )
        .await,
        2,
        "only Bravo's two real faces are ungrouped"
    );
    // The worker's guarded write cannot give a marked face a person, and the table does not allow it.
    assert!(
        sqlx::query("UPDATE faces SET person_id = $2 WHERE id = $1")
            .bind(marked)
            .bind(pa)
            .execute(&t.pool)
            .await
            .is_err()
    );
    t.teardown().await;
}

#[tokio::test]
async fn not_a_face_is_undone_by_clearing_it_and_survives_a_rescan_and_an_edit() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    let (alpha, bravo) = (identity(95), identity(96));
    let a = asset(&t.pool, owner).await;
    store(
        &t.pool,
        a,
        &[nf(B1, Some(shot(&alpha, 1))), nf(B2, Some(shot(&bravo, 2)))],
    )
    .await;
    let (f0, f1) = (face_of(&t.pool, a, 0).await, face_of(&t.pool, a, 1).await);
    not_a_face(&t.pool, f1).await;

    // A rotate forgets what nobody decided about but keeps the mark (and the scan waits for the new one).
    assert!(faces::forget_and_requeue(&t.pool, a, VERSION, true).await.unwrap());
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces").await, 1);
    store(
        &t.pool,
        a,
        &[
            nf([0.3, 0.6, 0.2, 0.2], Some(shot(&bravo, 12))),
            nf([0.7, 0.7, 0.2, 0.2], Some(shot(&alpha, 11))),
        ],
    )
    .await;
    let (n0, n1) = (face_of(&t.pool, a, 0).await, face_of(&t.pool, a, 1).await);
    assert!(![f0, f1].contains(&n0));
    let marks: Vec<(Uuid, bool)> = sqlx::query_as("SELECT id, not_face FROM faces WHERE asset_id = $1 ORDER BY idx")
        .bind(a)
        .fetch_all(&t.pool)
        .await
        .unwrap();
    assert_eq!(
        marks,
        vec![(n0, true), (n1, false)],
        "Bravo's face moved to index 0 and is still marked"
    );

    // A scan without fingerprints finds it again by its box.
    store(
        &t.pool,
        a,
        &[nf([0.3, 0.6, 0.2, 0.2], None), nf([0.7, 0.7, 0.2, 0.2], None)],
    )
    .await;
    assert_eq!(
        count(
            &t.pool,
            &format!("SELECT count(*) FROM faces WHERE asset_id = '{a}' AND not_face")
        )
        .await,
        1
    );

    // Undo: the face is an ordinary unassigned one again.
    sqlx::query("UPDATE faces SET not_face = false WHERE asset_id = $1")
        .bind(a)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM faces WHERE not_face").await, 0);
    t.teardown().await;
}

#[tokio::test]
async fn another_owners_faces_are_never_touched_by_a_mark_and_only_real_people_are_counted() {
    let Some(t) = TestDb::new().await else { return };
    let (owner, other) = (user(&t.pool).await, user(&t.pool).await);
    let alpha = identity(97);
    let mine = photos_of(&t.pool, owner, &alpha, 3, 1).await;
    let theirs = photos_of(&t.pool, other, &alpha, 3, 2).await;
    not_a_face(&t.pool, mine[0]).await;
    people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    people::run(&t.pool, other, &faces::SFACE).await.unwrap();
    // Mine: two real faces, no person. Theirs: three, one person.
    assert_eq!(count(&t.pool, "SELECT count(*) FROM people").await, 1);
    assert!(who(&t.pool, theirs[0]).await.0.is_some());
    assert_eq!(who(&t.pool, mine[1]).await.0, None);
    t.teardown().await;
}

#[tokio::test]
async fn the_nearest_neighbour_queries_use_the_models_index() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    photo_with(&t.pool, owner, shot(&identity(80), 1)).await;
    // Each model's queries are built from its descriptor: its model id and its dimension, so the planner finds its partial index.
    for m in faces::MODELS {
        let mut tx = t.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        let (model, hv) = (m.name, m.halfvec());
        let plan: Vec<String> = sqlx::query_scalar(&format!(
            "EXPLAIN SELECT f.id FROM faces f WHERE f.model = '{model}'
             ORDER BY f.embedding::{hv} <=> $1::text::{hv} LIMIT 5"
        ))
        .bind(cyanotype_core::embeddings::pg_literal(&identity_in(80, m.dim)))
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert!(plan.iter().any(|l| l.contains(m.index_name)), "{model}: {plan:#?}");
    }
    t.teardown().await;
}

#[tokio::test]
async fn the_suggestion_and_pending_queries_still_use_the_models_index_with_the_one_face_per_photo_check() {
    let Some(t) = TestDb::new().await else { return };
    let owner = user(&t.pool).await;
    photo_with(&t.pool, owner, shot(&identity(81), 1)).await;
    for m in faces::MODELS {
        let c = cyanotype_core::embeddings::pg_literal(&identity_in(81, m.dim));
        let mut tx = t.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await
            .unwrap();
        // On a table this small the planner prefers the owner indexes and a sort; without them (dropped in this transaction
        // only) it shows the plan that matters on a big library: the nearest-neighbour step is the model's HNSW index.
        sqlx::query("DROP INDEX faces_ungrouped_idx, faces_owner_idx")
            .execute(&mut *tx)
            .await
            .unwrap();
        let sug: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {}", people::suggestions_sql(m)))
            .bind(&c)
            .bind(owner)
            .bind(0.4f64)
            .bind(false)
            .bind(Uuid::new_v4())
            .bind(10i64)
            .persistent(false)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let pend: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {}", people::pending_counts_sql(m)))
            .bind(owner)
            .bind(0.4f64)
            .bind(false)
            .bind(None::<Uuid>)
            .persistent(false)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        for (what, plan) in [("suggestions", &sug), ("pending", &pend)] {
            assert!(
                plan.iter().any(|l| l.contains(m.index_name)),
                "{} {what}: {plan:#?}",
                m.name
            );
            // The per-photo check is an index lookup, never a scan of every face.
            assert!(
                plan.iter()
                    .any(|l| l.contains("Index Scan") && l.contains("on faces o")),
                "{} {what}: {plan:#?}",
                m.name
            );
        }
        if m.name == faces::SFACE.name {
            eprintln!(
                "PLAN suggestions:\n{}\nPLAN pending:\n{}",
                sug.join("\n"),
                pend.join("\n")
            );
        }
    }
    t.teardown().await;
}

// ---- cascades and the delete command ----------------------------------------------------------------------------------------

#[tokio::test]
async fn people_and_rejections_go_with_their_account_and_a_purged_photo_takes_its_rejections() {
    let Some(t) = TestDb::new().await else { return };
    let (me, other) = (user(&t.pool).await, user(&t.pool).await);
    let (a, fa) = photo_with(&t.pool, me, identity(90)).await;
    let (_, fb) = photo_with(&t.pool, other, identity(91)).await;
    let (p, q) = (
        person(&t.pool, me, Some("Person J")).await,
        person(&t.pool, other, Some("Person K")).await,
    );
    put(&t.pool, fa, p, "user").await;
    reject(&t.pool, fb, q).await;
    reject(&t.pool, fa, person(&t.pool, me, None).await).await;
    // The photo goes: its face and the face's rejection with it; the person stays, empty.
    sqlx::query("DELETE FROM assets WHERE id = $1")
        .bind(a)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_rejections").await, 1);
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people").await,
        3,
        "the people stay"
    );
    // Deleting a person sets its faces free and drops the rejections that named it.
    sqlx::query("DELETE FROM people WHERE id = $1")
        .bind(q)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(count(&t.pool, "SELECT count(*) FROM face_rejections").await, 0);
    assert_eq!(who(&t.pool, fb).await.0, None);
    // The account goes: its people and requests with it.
    people::request(&t.pool, me).await.unwrap();
    sqlx::query("DELETE FROM assets WHERE owner_id = $1")
        .bind(me)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(me)
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(
        count(&t.pool, &format!("SELECT count(*) FROM people WHERE owner_id = '{me}'")).await,
        0
    );
    assert_eq!(
        count(
            &t.pool,
            &format!("SELECT count(*) FROM people_runs WHERE owner_id = '{me}'")
        )
        .await,
        0
    );
    t.teardown().await;
}

#[tokio::test]
async fn delete_all_removes_people_and_rejections_and_counts_them_first() {
    let Some(t) = TestDb::new().await else { return };
    let (me, other) = (user(&t.pool).await, user(&t.pool).await);
    let (_, f1) = photo_with(&t.pool, me, identity(95)).await;
    let (_, f2) = photo_with(&t.pool, other, identity(96)).await;
    let (p, q) = (
        person(&t.pool, me, Some("Person L")).await,
        person(&t.pool, other, None).await,
    );
    put(&t.pool, f1, p, "user").await;
    reject(&t.pool, f2, p).await;
    reject(&t.pool, f2, q).await;
    let d = faces::delete_all(&t.pool, Some(me), true).await.unwrap();
    assert_eq!((d.faces, d.people, d.rejections), (1, 1, 0));
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people").await,
        2,
        "a dry run deletes nothing"
    );
    let d = faces::delete_all(&t.pool, Some(other), true).await.unwrap();
    assert_eq!((d.faces, d.people, d.rejections), (1, 1, 2));
    faces::delete_all(&t.pool, Some(me), false).await.unwrap();
    assert_eq!(
        count(&t.pool, "SELECT count(*) FROM people").await,
        1,
        "the other owner's person stays"
    );
    assert_eq!(count(&t.pool, "SELECT count(*) FROM people_runs").await, 1);
    faces::delete_all(&t.pool, None, false).await.unwrap();
    for table in ["people", "faces", "face_rejections", "people_runs", "face_scans"] {
        assert_eq!(
            count(&t.pool, &format!("SELECT count(*) FROM {table}")).await,
            0,
            "{table}"
        );
    }
    t.teardown().await;
}

// ---- cost -------------------------------------------------------------------------------------------------------------------

fn crowd(k: usize) -> Vec<Vec<f32>> {
    (0..k).map(|i| identity(i as u64 + 1)).collect()
}

/// How long one run takes on a big library (printed; `cargo test -p cyanotype-core --release --test people big_library -- --ignored
/// --nocapture`, with `PEOPLE_BIG_FACES` faces, default 30,000): 25 photos of each of many made-up identities, nobody known at first.
#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn big_library() {
    let Some(t) = TestDb::new().await else { return };
    let n: usize = std::env::var("PEOPLE_BIG_FACES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30_000);
    let owner = user(&t.pool).await;
    let ids = crowd(n / 25);
    let started = std::time::Instant::now();
    let mut assets: Vec<Uuid> = Vec::new();
    for chunk in (0..n).collect::<Vec<_>>().chunks(5_000) {
        let new: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO assets (owner_id, sha256, original_key, original_name, content_type, size_bytes, thumbhash)
             SELECT $1, sha256(gen_random_uuid()::text::bytea), 'k', 'p.jpg', 'image/jpeg', 1, '\\x01'
             FROM generate_series(1, $2::int) RETURNING id",
        )
        .bind(owner)
        .bind(chunk.len() as i32)
        .fetch_all(&t.pool)
        .await
        .unwrap();
        assets.extend(new);
    }
    for (c, chunk) in assets.chunks(5_000).enumerate() {
        let lits: Vec<String> = (0..chunk.len())
            .map(|i| {
                let k = c * 5_000 + i;
                cyanotype_core::embeddings::pg_literal(&shot(&ids[k % ids.len()], k as u64 + 1))
            })
            .collect();
        sqlx::query(&format!(
            "INSERT INTO faces (asset_id, owner_id, model, version, idx, box_x, box_y, box_w, box_h, landmarks, score, embedding)
             SELECT a, $1, '{MODEL}', 1, 0, 0.1, 0.1, 0.2, 0.2, array_fill(0.1::real, ARRAY[10]), 0.9, e::halfvec
             FROM unnest($2::uuid[], $3::text[]) AS u(a, e)"
        ))
        .bind(owner)
        .bind(chunk)
        .bind(&lits)
        .execute(&t.pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO face_scans (asset_id, model, version, faces) SELECT id, $2, 1, 1 FROM assets WHERE owner_id = $1",
    )
    .bind(owner)
    .bind(MODEL)
    .execute(&t.pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE faces").execute(&t.pool).await.unwrap();
    println!(
        "loaded {n} faces of {} identities in {:?}",
        ids.len(),
        started.elapsed()
    );
    let first = std::time::Instant::now();
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    println!("first run (nobody known): {:?} -> {r:?}", first.elapsed());
    let people_n = count(&t.pool, "SELECT count(*) FROM people").await;
    println!("{people_n} people for {} identities", ids.len());
    // 5 % new faces of known identities.
    for k in 0..n / 20 {
        let a = asset(&t.pool, owner).await;
        store(
            &t.pool,
            a,
            &[nf(B1, Some(shot(&ids[k % ids.len()], (n + k) as u64 + 7)))],
        )
        .await;
    }
    let second = std::time::Instant::now();
    let r = people::run(&t.pool, owner, &faces::SFACE).await.unwrap();
    println!(
        "second run ({} new faces, {people_n} people): {:?} -> {r:?}",
        n / 20,
        second.elapsed()
    );
    t.teardown().await;
}
