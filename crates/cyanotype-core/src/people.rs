//! People (docs/faces.md, "People"): the worker's grouping of the faces of `faces` into the `people` the owner names and corrects,
//! and the queries the API shares with it. The arithmetic and the thresholds are in [`crate::people_math`].
//!
//! A run is per owner and follows the shape of the near-duplicate scan (`duplicates`): `people_runs` holds the request, the worker
//! claims an owner whose faces have stopped arriving, and a request that comes in while it runs stays wanted. The decisions of the owner
//! always win: a face the owner put in a person (`assigned_by = 'user'`) is never moved, a face is never put in a person it was
//! rejected from (`face_rejections`), and a named person is never deleted or merged. Every write of a run is guarded in SQL
//! (`person_id IS NULL AND NOT not_face AND NOT EXISTS (rejection)`), so a decision the owner makes while a run is in flight is not overwritten.
//!
//! Two faces in one photo are two people, so the run never puts a face in a person who already has a face in that photo (the guard
//! below, also against what the run itself just placed) and, when two faces of one photo would join the same person, only the more
//! similar one does. Mistakes of that kind made before ([`repair_doubles`]) are undone at the start of a run, but only where the
//! worker made them: the owner may put two faces of one photo in one person (a mirror) and that is never touched.
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use sqlx::{PgConnection, PgExecutor, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    embeddings::pg_literal,
    faces::Model,
    people_math::{self as pm, Node},
};

/// A run waits until no face of the owner has been stored for this long (and none is queued or running), so a backfill of thousands of
/// photos groups once and not once per photo.
pub const QUIET_SECS: u64 = 120;
/// Faces per statement when asking the index for neighbours.
const CHUNK: usize = 400;

/// Ask for a run for `owner`: faces were stored for it, or the owner changed a person.
pub async fn request(db: impl PgExecutor<'_>, owner: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO people_runs (owner_id, requested_at) VALUES ($1, now())
         ON CONFLICT (owner_id) DO UPDATE SET requested_at = now()",
    )
    .bind(owner)
    .execute(db)
    .await?;
    Ok(())
}

/// [`request`] for the owner of `asset`, inside the transaction that stores the photo's faces.
pub async fn request_for_asset(db: &mut PgConnection, asset: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO people_runs (owner_id, requested_at) SELECT owner_id, now() FROM assets WHERE id = $1
         ON CONFLICT (owner_id) DO UPDATE SET requested_at = now()",
    )
    .bind(asset)
    .execute(db)
    .await?;
    Ok(())
}

/// The next owner whose run is due: wanted, not running, quiet for [`QUIET_SECS`], and with no `faces` job queued or running for
/// any of its photos (its library is still being scanned). Marks it started and returns it with the time of the request it answers.
pub async fn claim_due(db: &PgPool) -> Result<Option<(Uuid, OffsetDateTime)>> {
    // A run that started and never finished (the worker was killed) is retried after ten minutes.
    Ok(sqlx::query_as(
        "UPDATE people_runs SET started_at = now(), error = NULL
         WHERE owner_id = (
             SELECT r.owner_id FROM people_runs r
             WHERE r.requested_at IS NOT NULL
               AND (r.started_at IS NULL OR r.finished_at IS NULL AND r.started_at < now() - interval '10 minutes'
                    OR r.finished_at IS NOT NULL AND r.started_at <= r.finished_at)
               AND r.requested_at < now() - make_interval(secs => $1)
               AND NOT EXISTS (SELECT 1 FROM jobs j JOIN assets a ON a.id = j.asset_id
                               WHERE j.kind = 'faces' AND j.state IN ('queued', 'running') AND a.owner_id = r.owner_id)
             ORDER BY r.requested_at LIMIT 1 FOR UPDATE SKIP LOCKED)
         RETURNING owner_id, requested_at",
    )
    .bind(QUIET_SECS as f64)
    .fetch_optional(db)
    .await?
    .map(|(o, r): (Uuid, Option<OffsetDateTime>)| (o, r.unwrap_or_else(OffsetDateTime::now_utc))))
}

/// Record the end of a run. A request that arrived while it ran (a newer `requested_at`) stays wanted.
pub async fn finish(db: &PgPool, owner: Uuid, answered: OffsetDateTime, result: Result<Report, String>) -> Result<()> {
    let (assigned, created, grouped, error) = match &result {
        Ok(r) => (
            Some(r.assigned as i32),
            Some(r.created as i32),
            Some(r.grouped as i32),
            None,
        ),
        Err(e) => (None, None, None, Some(e.clone())),
    };
    sqlx::query(
        "UPDATE people_runs SET finished_at = now(), assigned = coalesce($3, assigned), created = coalesce($4, created),
                grouped = coalesce($5, grouped), error = $6,
                requested_at = CASE WHEN requested_at > $2 THEN requested_at END
         WHERE owner_id = $1",
    )
    .bind(owner)
    .bind(answered)
    .bind(assigned)
    .bind(created)
    .bind(grouped)
    .bind(error)
    .execute(db)
    .await?;
    Ok(())
}

/// What a run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Report {
    /// Unassigned faces that joined an existing person one by one.
    pub assigned: usize,
    /// New unnamed people.
    pub created: usize,
    /// Faces in those people, and in groups that joined an existing person.
    pub grouped: usize,
    /// Fingerprinted faces that were looked at, and how many of them stayed unassigned.
    pub looked_at: usize,
    pub left: usize,
    /// Automatic assignments undone because the person had two faces in one photo (see [`repair_doubles`]).
    pub repaired: usize,
}

struct Ungrouped {
    id: Uuid,
    asset_id: Uuid,
    embedding: Vec<f32>,
}

/// The owner's fingerprinted faces that no person has: of live photos, found by the current model.
async fn load_ungrouped(db: &PgPool, owner: Uuid, m: &Model) -> Result<Vec<Ungrouped>> {
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT f.id, f.asset_id, f.embedding::text FROM faces f JOIN assets a ON a.id = f.asset_id
         WHERE f.owner_id = $1 AND f.model = $2 AND f.person_id IS NULL AND NOT f.not_face AND f.embedding IS NOT NULL
           AND a.deleted_at IS NULL AND a.purging_at IS NULL AND a.primary_id IS NULL
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
         ORDER BY f.id",
    )
    .bind(owner)
    .bind(m.name)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, asset_id, e)| {
            let embedding = pm::parse_literal(&e).filter(|v| v.len() == m.dim)?;
            Some(Ungrouped {
                id,
                asset_id,
                embedding,
            })
        })
        .collect())
}

/// The index settings a nearest-neighbour step needs when most of what the index holds is filtered out (other owners, faces that
/// already have a person): the same as the search's, and local to the transaction.
async fn tune_index(tx: &mut PgConnection) -> Result<()> {
    sqlx::query(
        "SELECT set_config('hnsw.iterative_scan', 'relaxed_order', true), set_config('hnsw.ef_search', '200', true),
                set_config('hnsw.max_scan_tuples', '60000', true)",
    )
    .execute(tx)
    .await?;
    Ok(())
}

/// The centre (unit length) of every person's fingerprints, for `person` alone or the owner's whole list.
pub async fn centres(
    db: impl PgExecutor<'_>,
    owner: Uuid,
    person: Option<Uuid>,
    m: &Model,
) -> Result<Vec<(Uuid, Vec<f32>)>> {
    let sql = format!(
        "SELECT person_id, avg(embedding::vector({}))::text FROM faces f
         WHERE owner_id = $1 AND model = $2 AND person_id IS NOT NULL AND embedding IS NOT NULL AND ($3::uuid IS NULL OR person_id = $3)
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
         GROUP BY person_id",
        m.dim
    );
    let rows: Vec<(Uuid, String)> = sqlx::query_as(&sql)
        .bind(owner)
        .bind(m.name)
        .bind(person)
        .fetch_all(db)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(p, text)| {
            let v = pm::parse_literal(&text)?;
            let c = pm::centre([v.as_slice()])?;
            Some((p, c))
        })
        .collect())
}

async fn rejections(db: &PgPool, faces: &[Uuid]) -> Result<HashMap<Uuid, HashSet<Uuid>>> {
    let mut out: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
    for chunk in faces.chunks(5_000) {
        let rows: Vec<(Uuid, Uuid)> =
            sqlx::query_as("SELECT face_id, person_id FROM face_rejections WHERE face_id = ANY($1)")
                .bind(chunk)
                .fetch_all(db)
                .await?;
        for (f, p) in rows {
            out.entry(f).or_default().insert(p);
        }
    }
    Ok(out)
}

/// Put `faces` in `person` as the worker's decision: the ones that still have no person, were not rejected from it and whose photo has
/// no face of `person` yet (the owner may have decided meanwhile; a person placed by an earlier step of the run counts too, since each
/// step is its own statement). Faces of one photo in `faces` must be told apart by the caller: one statement sees none of its own writes.
/// Returns how many were.
async fn assign_guarded(db: &mut PgConnection, owner: Uuid, person: Uuid, faces: &[Uuid]) -> Result<u64> {
    Ok(sqlx::query(
        "UPDATE faces SET person_id = $3, assigned_by = 'auto'
         WHERE id = ANY($2) AND owner_id = $1 AND person_id IS NULL AND NOT not_face
           AND NOT EXISTS (SELECT 1 FROM face_rejections r WHERE r.face_id = faces.id AND r.person_id = $3)
           AND NOT EXISTS (SELECT 1 FROM faces o WHERE o.person_id = $3 AND o.asset_id = faces.asset_id AND o.model = faces.model)",
    )
    .bind(owner)
    .bind(faces)
    .bind(person)
    .execute(db)
    .await?
    .rows_affected())
}

/// Step one: each unassigned face joins the person of its nearest known faces when [`pm::choose_person`] says so. All the
/// decisions are made against the people as they were when the run began (a face that joins now does not become the anchor of the
/// next one), then applied. Never into a person who already has a face in the photo (the guard of [`assign_guarded`]), and of several
/// faces of one photo that would join the same person only the most similar does; the others wait. Returns the faces that joined.
async fn assign_nearest(db: &PgPool, owner: Uuid, pool: &[Ungrouped], m: &Model) -> Result<HashSet<Uuid>> {
    let (known,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM faces WHERE owner_id = $1 AND model = $2 AND person_id IS NOT NULL AND embedding IS NOT NULL)",
    )
    .bind(owner)
    .bind(m.name)
    .fetch_one(db)
    .await?;
    if !known {
        return Ok(HashSet::new());
    }
    let ids: Vec<Uuid> = pool.iter().map(|u| u.id).collect();
    let photo: HashMap<Uuid, Uuid> = pool.iter().map(|u| (u.id, u.asset_id)).collect();
    let rejected = rejections(db, &ids).await?;
    // The predicate and the expression repeat the index's (migrations 0029 and 0039).
    let (model, hv, t) = (m.name, m.halfvec(), &m.thresholds);
    let sql = format!(
        "SELECT u.id, n.person_id, n.sim FROM faces u
         CROSS JOIN LATERAL (
             SELECT f.person_id, 1 - (f.embedding::{hv} <=> u.embedding::{hv}) AS sim FROM faces f
             WHERE f.model = '{model}' AND f.owner_id = $1 AND f.person_id IS NOT NULL AND f.embedding IS NOT NULL
             ORDER BY f.embedding::{hv} <=> u.embedding::{hv} LIMIT {}
         ) n
         WHERE u.id = ANY($2)",
        pm::NEIGHBOURS
    );
    // Per person and photo the most similar face that wants in: (similarity, face).
    let mut decided: HashMap<(Uuid, Uuid), (f32, Uuid)> = HashMap::new();
    for chunk in ids.chunks(CHUNK) {
        let mut tx = db.begin().await?;
        tune_index(&mut tx).await?;
        let rows: Vec<(Uuid, Uuid, f64)> = sqlx::query_as(&sql)
            .bind(owner)
            .bind(chunk)
            .persistent(false)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut by_face: HashMap<Uuid, Vec<(Uuid, f32)>> = HashMap::new();
        for (f, p, s) in rows {
            by_face.entry(f).or_default().push((p, s as f32));
        }
        for (face, neigh) in by_face {
            let none = HashSet::new();
            let no = rejected.get(&face).unwrap_or(&none);
            if let Some(p) = pm::choose_person(&neigh, no, t.assign, t.assign_margin) {
                let sim = neigh
                    .iter()
                    .filter(|(q, _)| *q == p)
                    .map(|(_, s)| *s)
                    .fold(f32::MIN, f32::max);
                let best = decided.entry((p, photo[&face])).or_insert((sim, face));
                if sim > best.0 || sim == best.0 && face < best.1 {
                    *best = (sim, face);
                }
            }
        }
    }
    let mut by_person: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for ((person, _), (_, face)) in decided {
        by_person.entry(person).or_default().push(face);
    }
    let mut done = HashSet::new();
    for (person, faces) in by_person {
        let mut tx = db.begin().await?;
        // Which ones took is told by a second look: the guard may have refused some.
        assign_guarded(&mut tx, owner, person, &faces).await?;
        let took: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM faces WHERE id = ANY($1) AND person_id = $2")
            .bind(&faces)
            .bind(person)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        done.extend(took);
    }
    Ok(done)
}

/// Step two: the faces still without a person are grouped ([`pm::group`]) over the nearest-neighbour graph among themselves. A group
/// of several faces next to exactly one known person joins them; a group that is no one's and has [`pm::MIN_FACES`] faces from
/// [`pm::MIN_PHOTOS`] photos becomes a new unnamed person; the rest wait. Returns `(people made, faces placed)`.
async fn group_rest(db: &PgPool, owner: Uuid, rest: &[&Ungrouped], m: &Model) -> Result<(usize, usize)> {
    if rest.len() < 2 {
        return Ok((0, 0));
    }
    let (model, hv, t) = (m.name, m.halfvec(), &m.thresholds);
    let index: HashMap<Uuid, usize> = rest.iter().enumerate().map(|(i, u)| (u.id, i)).collect();
    let mut photo_of: HashMap<Uuid, u32> = HashMap::new();
    let photos: Vec<u32> = rest
        .iter()
        .map(|u| {
            let n = photo_of.len() as u32;
            *photo_of.entry(u.asset_id).or_insert(n)
        })
        .collect();
    let sql = format!(
        "SELECT u.id, n.id, n.sim FROM faces u
         CROSS JOIN LATERAL (
             SELECT f.id, 1 - (f.embedding::{hv} <=> u.embedding::{hv}) AS sim FROM faces f
             WHERE f.model = '{model}' AND f.owner_id = $1 AND f.person_id IS NULL AND NOT f.not_face AND f.embedding IS NOT NULL
             ORDER BY f.embedding::{hv} <=> u.embedding::{hv} LIMIT {}
         ) n
         WHERE u.id = ANY($2)",
        pm::NEIGHBOURS + 1
    );
    let mut edges: Vec<(f32, u32, u32)> = Vec::new();
    let ids: Vec<Uuid> = rest.iter().map(|u| u.id).collect();
    for chunk in ids.chunks(CHUNK) {
        let mut tx = db.begin().await?;
        tune_index(&mut tx).await?;
        let rows: Vec<(Uuid, Uuid, f64)> = sqlx::query_as(&sql)
            .bind(owner)
            .bind(chunk)
            .persistent(false)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        for (a, b, s) in rows {
            let (Some(&i), Some(&j)) = (index.get(&a), index.get(&b)) else {
                continue;
            };
            if i < j && s as f32 >= t.link {
                edges.push((s as f32, i as u32, j as u32));
            }
        }
    }
    let nodes: Vec<Node> = rest
        .iter()
        .zip(&photos)
        .map(|(u, p)| Node {
            embedding: &u.embedding,
            photo: *p,
        })
        .collect();
    let groups = pm::group(&nodes, &mut edges, t.merge);
    let people = centres(db, owner, None, m).await?;
    let rejected = rejections(db, &ids).await?;
    // First every group's fate, against the people as they were before this step; then the writes. A group that joins a person gives
    // up the faces whose photo has a more similar face of another group joining the same person (two groups may share a photo: the
    // step above only refuses to join them into one).
    enum Fate {
        Join(Uuid),
        New,
    }
    let mut fates: Vec<(&Vec<usize>, Vec<Uuid>, Fate)> = Vec::new();
    let mut best: HashMap<(Uuid, Uuid), (f32, Uuid)> = HashMap::new();
    for g in groups.iter().filter(|g| g.len() >= 2) {
        let faces: Vec<Uuid> = g.iter().map(|i| rest[*i].id).collect();
        let n_photos = g.iter().map(|i| photos[*i]).collect::<HashSet<_>>().len();
        let Some(c) = pm::centre(g.iter().map(|i| rest[*i].embedding.as_slice())) else {
            continue;
        };
        // People the group may join: none of its faces was rejected from them.
        let banned: HashSet<Uuid> = faces
            .iter()
            .flat_map(|f| rejected.get(f).into_iter().flatten().copied())
            .collect();
        let near: Vec<(Uuid, f32)> = people
            .iter()
            .filter(|(p, _)| !banned.contains(p))
            .map(|(p, v)| (*p, pm::dot(&c, v)))
            .collect();
        if let Some(person) = pm::choose_person(&near, &HashSet::new(), t.join, t.assign_margin) {
            let centre = &people
                .iter()
                .find(|(p, _)| *p == person)
                .expect("chosen from the list")
                .1;
            for i in g {
                let sim = pm::dot(&rest[*i].embedding, centre);
                let e = best.entry((person, rest[*i].asset_id)).or_insert((sim, rest[*i].id));
                if sim > e.0 || sim == e.0 && rest[*i].id < e.1 {
                    *e = (sim, rest[*i].id);
                }
            }
            fates.push((g, faces, Fate::Join(person)));
        } else if near.iter().any(|(_, s)| *s >= t.join) {
            // Two people it could be: left to the owner (suggestions).
        } else if pm::big_enough(faces.len(), n_photos) {
            fates.push((g, faces, Fate::New));
        }
    }
    let (mut made, mut placed) = (0, 0);
    for (g, mut faces, fate) in fates {
        let mut tx = db.begin().await?;
        match fate {
            Fate::Join(person) => {
                let winners: HashSet<Uuid> = g
                    .iter()
                    .filter(|i| best[&(person, rest[**i].asset_id)].1 == rest[**i].id)
                    .map(|i| rest[*i].id)
                    .collect();
                faces.retain(|f| winners.contains(f));
                placed += assign_guarded(&mut tx, owner, person, &faces).await? as usize;
            }
            Fate::New => {
                let person: Uuid = sqlx::query_scalar("INSERT INTO people (owner_id) VALUES ($1) RETURNING id")
                    .bind(owner)
                    .fetch_one(&mut *tx)
                    .await?;
                let took = assign_guarded(&mut tx, owner, person, &faces).await? as usize;
                if took >= pm::MIN_FACES {
                    made += 1;
                    placed += took;
                } else {
                    // The owner decided about some of them meanwhile: not a group any more.
                    tx.rollback().await?;
                    continue;
                }
            }
        }
        tx.commit().await?;
    }
    Ok((made, placed))
}

/// The undoing of the worker's share of a certain mistake: a person with two or more faces in one photo (two faces in one photo are two
/// people) where at least one was put there by the worker (`assigned_by = 'auto'`). The faces the owner put there stay and the worker's
/// others go (no rejection is written: it was not the owner's decision, and [`assign_guarded`] keeps them from coming back); when the
/// owner placed none, the worker's face most similar to the centre of the person stays. That centre is the mean of the person's faces
/// in photos without such a conflict, because the faces in question would pull it towards the very mistake; a person with nothing else
/// falls back to the mean of the faces in question. Two faces the owner placed in one photo (a mirror) are not touched. Like the
/// grouping it reads only live photos' faces that the model has scanned, and no stack members. Returns how many were unassigned.
async fn repair_doubles(db: &PgPool, owner: Uuid, m: &Model) -> Result<usize> {
    type Row = (Uuid, bool, Option<Vec<f32>>);
    let rows: Vec<(Uuid, Uuid, Uuid, String, Option<String>)> = sqlx::query_as(
        "WITH dup AS (
             SELECT person_id, asset_id FROM faces WHERE owner_id = $1 AND model = $2 AND person_id IS NOT NULL
             GROUP BY person_id, asset_id HAVING count(*) > 1 AND bool_or(assigned_by = 'auto'))
         SELECT f.id, f.person_id, f.asset_id, f.assigned_by, f.embedding::text FROM faces f
         JOIN dup d ON d.person_id = f.person_id AND d.asset_id = f.asset_id JOIN assets a ON a.id = f.asset_id
         WHERE f.model = $2 AND a.deleted_at IS NULL AND a.purging_at IS NULL AND a.primary_id IS NULL
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
         ORDER BY f.id",
    )
    .bind(owner)
    .bind(m.name)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    // (person, photo) -> its faces, by id: (id, assigned by the worker, fingerprint).
    let mut spots: HashMap<(Uuid, Uuid), Vec<Row>> = HashMap::new();
    for (id, person, asset, by, e) in rows {
        let e = e.and_then(|e| pm::parse_literal(&e)).filter(|v| v.len() == m.dim);
        spots.entry((person, asset)).or_default().push((id, by == "auto", e));
    }
    let (persons, assets): (Vec<Uuid>, Vec<Uuid>) = spots.keys().copied().unzip();
    let sql = format!(
        "SELECT f.person_id, avg(f.embedding::vector({}))::text FROM faces f
         WHERE f.owner_id = $1 AND f.model = $2 AND f.person_id = ANY($3) AND f.embedding IS NOT NULL
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
           AND NOT EXISTS (SELECT 1 FROM unnest($3::uuid[], $4::uuid[]) d(p, a) WHERE d.p = f.person_id AND d.a = f.asset_id)
         GROUP BY f.person_id",
        m.dim
    );
    let rest: Vec<(Uuid, String)> = sqlx::query_as(&sql)
        .bind(owner)
        .bind(m.name)
        .bind(&persons)
        .bind(&assets)
        .fetch_all(db)
        .await?;
    let mut centre_of: HashMap<Uuid, Vec<f32>> = rest
        .into_iter()
        .filter_map(|(p, text)| Some((p, pm::centre([pm::parse_literal(&text)?.as_slice()])?)))
        .collect();
    let bare: HashSet<Uuid> = persons.iter().copied().filter(|p| !centre_of.contains_key(p)).collect();
    for person in &bare {
        let all = spots.iter().filter(|((p, _), _)| p == person).flat_map(|(_, v)| v);
        if let Some(c) = pm::centre(all.filter_map(|f| f.2.as_deref())) {
            centre_of.insert(*person, c);
        }
    }
    let (mut ids, mut from): (Vec<Uuid>, Vec<Uuid>) = (Vec::new(), Vec::new());
    for ((person, _), faces) in &spots {
        // The owner's own choices stay as they are; if there are none, one of the worker's stays.
        let keep = if faces.iter().any(|f| !f.1) {
            None
        } else {
            let score = |f: &Row| match (&f.2, centre_of.get(person)) {
                (Some(e), Some(c)) => pm::dot(e, c),
                _ => f32::MIN,
            };
            // Ties (and faces without a fingerprint) go to the lowest id: the faces are in that order.
            faces
                .iter()
                .fold(None::<&Row>, |b, f| match b {
                    Some(b) if score(b) >= score(f) => Some(b),
                    _ => Some(f),
                })
                .map(|f| f.0)
        };
        for f in faces.iter().filter(|f| f.1 && Some(f.0) != keep) {
            ids.push(f.0);
            from.push(*person);
        }
    }
    // Guarded like every write: a face the owner has just decided about or moved stays.
    Ok(sqlx::query(
        "UPDATE faces SET person_id = NULL FROM unnest($2::uuid[], $3::uuid[]) u(id, p)
         WHERE faces.id = u.id AND faces.owner_id = $1 AND faces.person_id = u.p AND faces.assigned_by = 'auto'",
    )
    .bind(owner)
    .bind(&ids)
    .bind(&from)
    .execute(db)
    .await?
    .rows_affected() as usize)
}

/// Group one owner's faces (see the module comment). Safe to run again at any time, and to run twice at once.
pub async fn run(db: &PgPool, owner: Uuid, m: &Model) -> Result<Report> {
    // First, so the faces it frees are grouped again in this very run (into someone else, never back: the guard).
    let mut report = Report {
        repaired: repair_doubles(db, owner, m).await?,
        ..Report::default()
    };
    let pool = load_ungrouped(db, owner, m).await?;
    report.looked_at = pool.len();
    let joined = assign_nearest(db, owner, &pool, m).await?;
    report.assigned = joined.len();
    let rest: Vec<&Ungrouped> = pool.iter().filter(|u| !joined.contains(&u.id)).collect();
    let (made, placed) = group_rest(db, owner, &rest, m).await?;
    report.created = made;
    report.grouped = placed;
    report.left = rest.len().saturating_sub(placed);
    // An unnamed person whose faces are all gone (photos purged, faces taken out) is not kept. A named one never is.
    sqlx::query(
        "DELETE FROM people p WHERE p.owner_id = $1 AND p.name IS NULL
           AND NOT EXISTS (SELECT 1 FROM faces f WHERE f.person_id = p.id)",
    )
    .bind(owner)
    .execute(db)
    .await?;
    Ok(report)
}

/// Ask for a first run for every owner who has fingerprinted faces and has never been grouped (faces stored before People existed).
/// Owners that already have a request or a finished run are left alone. Returns how many were asked.
pub async fn request_missing(db: impl PgExecutor<'_>) -> Result<u64> {
    Ok(sqlx::query(
        "INSERT INTO people_runs (owner_id, requested_at)
         SELECT DISTINCT owner_id, now() FROM faces WHERE person_id IS NULL AND NOT not_face AND embedding IS NOT NULL
         ON CONFLICT (owner_id) DO NOTHING",
    )
    .execute(db)
    .await?
    .rows_affected())
}

/// An unassigned face that looks like a person ("Is this X?").
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub face_id: Uuid,
    pub asset_id: Uuid,
    pub bbox: [f32; 4],
    /// Cosine similarity to the centre of the person's faces.
    pub similarity: f32,
}

/// The statement of [`suggestions`] (`$1` the centre as text, `$2` owner, `$3` threshold, `$4` unlocked, `$5` person, `$6` limit); public
/// for the test that its plan uses the model's index.
#[doc(hidden)]
pub fn suggestions_sql(m: &Model) -> String {
    let (model, hv) = (m.name, m.halfvec());
    format!(
        "WITH nn AS MATERIALIZED (
             SELECT f.id, 1 - (f.embedding::{hv} <=> $1::text::{hv}) AS sim FROM faces f
             WHERE f.model = '{model}' AND f.owner_id = $2 AND f.person_id IS NULL AND NOT f.not_face AND f.embedding IS NOT NULL
             ORDER BY f.embedding::{hv} <=> $1::text::{hv} LIMIT 300)
         SELECT f.id, f.asset_id, f.box_x, f.box_y, f.box_w, f.box_h, nn.sim FROM nn
         JOIN faces f ON f.id = nn.id JOIN assets a ON a.id = f.asset_id
         WHERE nn.sim >= $3 AND a.deleted_at IS NULL AND a.purging_at IS NULL AND a.primary_id IS NULL AND (NOT a.hidden OR $4)
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
           AND NOT EXISTS (SELECT 1 FROM face_rejections r WHERE r.face_id = f.id AND r.person_id = $5)
           AND NOT EXISTS (SELECT 1 FROM faces o WHERE o.person_id = $5 AND o.asset_id = f.asset_id AND o.model = f.model)
         ORDER BY nn.sim DESC, f.id LIMIT $6"
    )
}

/// The unassigned faces closest to the centre of `person`'s faces, at least the model's `suggest` threshold similar, not rejected from it and not in a photo where it already has a face, in live
/// photos (hidden ones only with `unlocked`), best first. Empty for a person without fingerprinted faces.
pub async fn suggestions(
    db: &PgPool,
    m: &Model,
    owner: Uuid,
    person: Uuid,
    unlocked: bool,
    limit: i64,
) -> Result<Vec<Suggestion>> {
    let Some((_, centre)) = centres(db, owner, Some(person), m).await?.pop() else {
        return Ok(Vec::new());
    };
    let t = &m.thresholds;
    let sql = suggestions_sql(m);
    let mut tx = db.begin().await?;
    tune_index(&mut tx).await?;
    let rows: Vec<(Uuid, Uuid, f32, f32, f32, f32, f64)> = sqlx::query_as(&sql)
        .bind(pg_literal(&centre))
        .bind(owner)
        .bind(f64::from(t.suggest))
        .bind(unlocked)
        .bind(person)
        .bind(limit)
        .persistent(false)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(face_id, asset_id, x, y, w, h, s)| Suggestion {
            face_id,
            asset_id,
            bbox: [x, y, w, h],
            similarity: s as f32,
        })
        .collect())
}

/// The statement of [`pending_counts`] (`$1` owner, `$2` threshold, `$3` unlocked, `$4` one person or NULL); public for the test that its
/// plan uses the model's index.
#[doc(hidden)]
pub fn pending_counts_sql(m: &Model) -> String {
    let (model, hv, dim) = (m.name, m.halfvec(), m.dim);
    format!(
        "WITH centres AS MATERIALIZED (
             SELECT f.person_id, avg(f.embedding::vector({dim})) AS c
             FROM faces f JOIN people p ON p.id = f.person_id
             WHERE f.owner_id = $1 AND f.model = '{model}' AND f.embedding IS NOT NULL
               AND p.owner_id = $1 AND p.name IS NOT NULL AND NOT p.hidden AND ($4::uuid IS NULL OR p.id = $4)
               AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = f.asset_id AND s.model = f.model)
             GROUP BY f.person_id)
         SELECT c.person_id, count(*) FROM centres c
         CROSS JOIN LATERAL (
             SELECT n.id, n.asset_id FROM (
                 SELECT f.id, f.asset_id, 1 - (f.embedding::{hv} <=> c.c::{hv}) AS sim FROM faces f
                 WHERE f.model = '{model}' AND f.owner_id = $1 AND f.person_id IS NULL AND NOT f.not_face AND f.embedding IS NOT NULL
                 ORDER BY f.embedding::{hv} <=> c.c::{hv} LIMIT 300) n
             WHERE n.sim >= $2) nn
         JOIN assets a ON a.id = nn.asset_id
         WHERE a.deleted_at IS NULL AND a.purging_at IS NULL AND a.primary_id IS NULL AND (NOT a.hidden OR $3)
           AND EXISTS (SELECT 1 FROM face_scans s WHERE s.asset_id = nn.asset_id AND s.model = '{model}')
           AND NOT EXISTS (SELECT 1 FROM face_rejections r WHERE r.face_id = nn.id AND r.person_id = c.person_id)
           AND NOT EXISTS (SELECT 1 FROM faces o WHERE o.person_id = c.person_id AND o.asset_id = nn.asset_id AND o.model = '{model}')
         GROUP BY c.person_id"
    )
}

/// How many "Is this X?" suggestions wait for each named, shown person of `owner` (`only` one of them): the unassigned faces
/// [`suggestions`] would list, counted in one statement for all of them (the centre of each person's faces is an `avg`, and each is
/// asked the index through a lateral join, and a face is not counted for a person who already has a face in its photo), so the people list costs one query and not one per person. People without a pending
/// suggestion are left out. Like [`suggestions`] it looks at the 300 nearest faces of each person.
pub async fn pending_counts(
    db: &PgPool,
    m: &Model,
    owner: Uuid,
    only: Option<Uuid>,
    unlocked: bool,
) -> Result<HashMap<Uuid, i64>> {
    let t = &m.thresholds;
    let sql = pending_counts_sql(m);
    let mut tx = db.begin().await?;
    tune_index(&mut tx).await?;
    let rows: Vec<(Uuid, i64)> = sqlx::query_as(&sql)
        .bind(owner)
        .bind(f64::from(t.suggest))
        .bind(unlocked)
        .bind(only)
        .persistent(false)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows.into_iter().collect())
}
