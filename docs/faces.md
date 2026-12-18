# Faces in photos

The worker can find the faces in every photo and keep a fingerprint (an *embedding*, 128 numbers; 512 with the opt-in recognizers) of each, and group the fingerprints into
people that the owner names and corrects: a People page, a page for each person, the people in a photo's Info panel, "Is this X?" suggestions and
"Not this person" and "Not a face". It finds groups to propose; it never claims to know who anyone is.

**It is off by default.** `FACES_ENABLED=1` turns it on (worker and assets service); leave it unset and no job is queued, no model is read, nothing
is stored, the People routes of the API answer `404` as if they did not exist and the web app shows no People entry anywhere. A face fingerprint is biometric data about the people in a library, some of whom never agreed to anything: read
"Privacy" below before switching it on.

## Contents

- [What it does](#what-it-does)
- [People: grouping, naming and fixing](#people-grouping-naming-and-fixing)
- [People in search, albums and bulk actions](#people-in-search-albums-and-bulk-actions)
- [Privacy](#privacy)
- [Models, licences and provenance](#models-licences-and-provenance)
- [Better recognizers, opt in](#better-recognizers-opt-in)
- [Small faces, opt in](#small-faces-opt-in)
- [Bake-off](#bake-off)
- [Settings](#settings)
- [Cost: time and memory](#cost-time-and-memory)
- [Operating it](#operating-it)
- [Tests](#tests)

## What it does

1. After a photo's `embed` job (search indexing) finishes, a `faces` job is queued for it at backfill priority. When the feature is switched on
   on an existing library, the worker's sweep (every 15 minutes) queues one for every photo that has a preview and has not been scanned. That
   is the backfill. The sweep also covers a model switch and lost jobs.
2. The job runs in a loop of its own, after everything else: it takes a job only when no thumbnail, metadata, embed, text or other
   foreground job is runnable, and it shares the embed loop's one-at-a-time permit, so the search model, the text model and the face models never
   work at the same moment. The models load on the first job and are dropped after five quiet minutes, like the others.
3. It reads the photo's **preview** (`preview.webp`, at most 1440 px on the long edge), never the original (unless the opt-in `FACES_SMALL_FACES` pass below is on), so there is no large decode
   and nothing to refuse for memory. While it runs it holds 96 MB of the worker's byte budget (`WORKER_MEMORY_BUDGET_MB`; 296 MB with the opt-in ResNet-50, see "Cost: time and memory").
4. YuNet finds the faces and five landmarks each (eyes, nose, mouth corners). Each face that is at least 32 px (shorter side of its box,
   in the preview) is aligned to the 112 x 112 ArcFace template (a similarity transform of its landmarks; code and unit tests in
   `crates/cyanotype-faces/src/align.rs`) and the recognizer (SFace unless `FACES_RECOGNIZER` says otherwise) turns the crop into a unit-length
   fingerprint (128 dimensions; 512 for the opt-in ArcFace networks). Smaller faces are stored without one (a guess at 20 px would only join strangers). With the opt-in
   `FACES_SMALL_FACES=1` a later, lowest-priority pass reads the original for the faces this step cannot fingerprint, see "Small faces, opt in".
5. The result replaces the photo's rows for this model in one transaction (`faces`) and records that the photo was scanned, also when it has no
   faces (`face_scans`), so running the job again never duplicates a face. What the owner decided about the photo's earlier faces (their person,
   rejections, a chosen cover) is carried over to the new ones, see below.

### Is the preview enough?

For people it is, with one limit worth knowing. A face has to be at least 32 px in the *preview* to get a fingerprint, and the preview is 1440 px
on its long edge: a face needs a shorter side of about 2.2 % of the photo's long edge. Smaller faces (people far away, big crowds) are found
without a fingerprint or missed. A pass over the original (a 24 MP decode is 100 MB or more, and the budget is 640 MB shared with thumbnails)
would reach smaller faces and was not worth the memory risk for a first version (the opt-in below does it with a known bound); a face that small is also the one the recognizer is least sure
about (the table below). If the People
page needs it, the way is a second, optional pass that decodes the original in reduced form and searches it in tiles, not a bigger preview: that is `FACES_SMALL_FACES=1`, see "Small faces, opt in".

## People: grouping, naming and fixing

Migration 0030 adds `people` (owner, optional name, hidden, optional cover face), `face_rejections` (face, person: "this face is not that
person"), `people_runs` (the request and state of a grouping run, one row per owner), and gives `faces.person_id` its foreign key (a deleted
person frees its faces) and `faces.assigned_by` (`auto` or `user`).

### The grouping run (worker)

A run is per owner. It is not a row of the job queue (those are per photo) but follows the near-duplicate scan: the faces job asks for a run when it
stores faces (`people_runs.requested_at`), and the loop in `apps/worker/src/people.rs` takes an owner when **none of that owner's photos has a
`faces` job queued or running and the last request is two minutes old** (`QUIET_SECS`), so a backfill of thousands of photos groups once, and
only when no thumbnail, metadata, embed, text or other foreground job is runnable. A request made while a run is going stays wanted. On start and
hourly, owners with fingerprinted faces and no run on record (faces stored before People existed) are asked once. A run does this, in order:

0. **Repairing doubles.** A person with two or more faces in one photo, where at least one was put there by an earlier run (`assigned_by = 'auto'`), is a certain
   mistake: two faces in one photo are two people. The faces the owner put there stay, and the automatic others are unassigned; if the owner put none, the
   automatic face most similar to the centre of the person stays and the other automatic ones are unassigned. The centre is the mean of the person's faces in
   photos that have no such conflict (the faces in question would pull it towards the mistake); a person with nothing else uses the mean of the faces in question.
   No rejection is written (it was not the owner's decision); steps 1 and 3 keep the faces from rejoining, and the freed faces are grouped again in this run (into
   someone else, or they wait). Only live photos that are not stack members are looked at, like the rest of the run. The count is `repaired` in the log line and
   the `people.repaired` metric (it is not stored in `people_runs`: no column for it, and the run table is only read for its state).
1. **Joining people already known.** Every unassigned, fingerprinted face of a live photo asks the model's HNSW index (the same expression and
   predicate as the migration, with the search's iterative-scan settings, because most of the index is other owners' and assigned faces) for its 12
   nearest faces that have a person. It joins the person of the single most similar one when that is at least **0.60**, the next person is at least
   **0.08** behind, and the face was not rejected from that person. All decisions are made against the people as they were when the run began (a
   face that joins now is not an anchor for the next), then applied. **A face never joins a person who already has a face in its photo**, and when two faces of one photo
   would join the same person only the more similar one does (the other stays unassigned for a later run).
2. **Grouping the rest.** The still unassigned faces get a 12-nearest-neighbours graph among themselves; edges are pairs at least **0.55** alike. Edges
   are taken strongest first, and two groups join only if **no photo is in both** (two faces in one photo are two people) and the cosine of their
   centres (the mean fingerprint of each) is at least **0.50**: a single link joins strangers' chains through look-alikes, a centre does not.
3. **What a group becomes.** A group of two or more faces whose centre is at least **0.55** from exactly one known person (none of its faces
   rejected from them) joins that person (the faces whose photo the person already has a face in stay out, and when two groups share a photo and both join the same person, only
   the face more similar to the person's centre joins); if two people are that near it is left alone. Otherwise a group of at least **3 faces from at least 2
   photos** becomes a new unnamed person. Smaller or uncertain groups stay unassigned until they grow.
4. Unnamed people left without any face are removed. **Named people are never deleted or merged automatically.**

**The owner's decisions always win.** A face the owner put in a person (`assigned_by = 'user'`) is never moved; a face is never assigned to a person it
was rejected from; every write of a run is guarded in SQL (`person_id IS NULL AND NOT EXISTS (rejection)`), so a decision made while a run is going
is not overwritten. Faces without a fingerprint (under 32 px) are never grouped. Automatic assignments are not revisited, with one exception: a person's second
face in the same photo is a certain mistake and the run undoes the automatic ones (step 0, never a face the owner placed); any other wrong one is fixed with
"Not this person", which also stops it coming back. The owner is not held to the one-face-per-photo rule: they may put two faces of one photo in one person (a
mirror, a photo of a photo) and that is neither blocked nor undone, and the rule only limits what the run and the suggestions do on their own. "Is this X?"
suggestions and the pending counts leave out faces whose photo already has a face of that person (the write guards of the run are the same check in SQL, so a
decision made while a run is going still wins).

### A new scan keeps the decisions

`faces::store` matches each new face of a photo to one of its earlier faces (one to one, strongest first): first by fingerprint (cosine at least the model's same-face threshold, 0.363 for SFace, see the table below, only when both come from the same model: a rotate, a crop or a
new version of the model), then by box overlap (IoU at least 0.5: a face without a fingerprint, or another model: a recognizer switch, see "Better recognizers, opt in").
Only faces somebody decided about take part (a person, a rejection, a cover, "Not a face"), so an undecided row of the same model never takes a new face from the row that holds the decision. The new face takes over the person and who decided, the rejections and being a cover. After a rotate or crop
the photo's scan is forgotten, and the faces the owner decided about wait, unread (every reader asks for a photo with a scan), until the new scan finds
them again. A face marked "Not a face" (below) is carried over the same way. Faces of another model keep their rows until the sweep prunes them, but give up what moved on, so a person is counted once, and their scan record of the photo goes (nothing reads their rows any more, and
a switch back before the library is covered scans the photo again instead of finding a record and pruning the rows that hold the decisions). A face the small-face pass found that the owner decided about is kept across a rescan, see "Small faces, opt in". Tests:
`crates/cyanotype-core/tests/people.rs` and the faces job test in `apps/worker/src/faces.rs`.

### How the thresholds were chosen

The numbers in this section and in the list above are **SFace's**. A cosine means something different to every recognizer, so each model carries its own set
(`cyanotype_core::people_math::Thresholds`, held by `cyanotype_core::faces::Model`; the grouping run, the suggestions and the carrying over of decisions read the active model's):

| | SFace (measured) | ArcFace MobileFaceNet (**provisional**) | ArcFace ResNet-50 (**provisional**) |
| --- | --- | --- | --- |
| same face in the same photo (carrying decisions over) | 0.363 | 0.27 | 0.25 |
| suggest ("Is this X?") | 0.45 | 0.36 | 0.42 |
| merge (centres of two groups) | 0.50 | 0.41 | 0.43 |
| link (edges of the grouping graph) | 0.55 | 0.46 | 0.45 |
| join (a group joins a person) | 0.55 | 0.46 | 0.45 |
| assign (a face joins a person) | 0.60 | 0.52 | 0.50 |
| assign margin over the next person | 0.08 | 0.07 | 0.06 |

**A check on one real library** (2026-12, a family library: 1,718 fingerprinted faces in 1,384 photos, 8 named people, 101 faces placed by the owner and 35 refused
suggestions; the same faces and alignment fingerprinted by each recognizer). It is one library, and most of its labels were made by SFace, which favours SFace in the pair
measures and counts against it in the owner's-answers one:

| | SFace | ArcFace MobileFaceNet | ArcFace ResNet-50 |
| --- | --- | --- | --- |
| same-person pairs kept while 0.1 % of pairs of different named people match | 39.9 % | 64.8 % | 90.9 % |
| same-person pairs kept while 1 % of pairs of two faces in one photo match | 48.3 % | 65.7 % | 88.8 % |
| the owner's yes and no told apart (AUC, face against the person's centre) | 0.67 | 0.89 | 0.91 |
| of 97 faces the owner placed by hand, would join on their own | 55 | 64 | 88 |

Relatives are far more alike than the strangers of the public set: with SFace, 749 pairs of faces of different named people scored 0.45 or more (none on the public set), which is
where its refused suggestions sat (28 of 35 between 0.45 and 0.60). ResNet-50's `suggest` was raised from 0.35 to **0.42** on these answers (0.35 would have suggested 29 % of the
refused faces again; 0.42 keeps 84 % of the accepted ones and drops 86 % of the refused); MobileFaceNet's 0.36 was already its best cut (81 % and 91 %). ResNet-50's `merge` moved from 0.40 to
0.43 with it, because what is done unasked must ask for more than what is suggested; that library leaves room for it (the centres of two different named people were at most 0.31 alike,
those of two small halves of one person at least 0.76). The other values are unchanged and still provisional.

The ArcFace values are **provisional**. They come from a calibration on this public set (the cosine that gives the same stranger-match risk as SFace's value, then moved toward 0.5, the
figure Immich runs ArcFace at, for safety). The set is small (22 people, one face per photo) and is not a library, so they should be **re-calibrated on a real, labelled library** before anyone relies on them; until then
they lean to splitting a person rather than joining two. `people_math` has a test that every set keeps the orderings the grouping rules assume (suggest < merge <= link <= join <= assign, assign above the same-face value).

`cargo test --release -p cyanotype-faces --test bakeoff clustering -- --ignored --nocapture` (the evaluation set above, the largest face of each of 130 photos
of 22 people; setup as for the bake-off). The set is small and every face is in its own photo, so it measures how far apart fingerprints are, not
how a library behaves. The numbers that matter, and the reasoning that goes beyond them:

| cosine at least | genuine pairs kept | impostor pairs (of 8,049) | chance that one of M strangers' faces is this alike (tail fitted to the top 5 %) M=1,000 / 10,000 |
| --- | --- | --- | --- |
| 0.40 | 92.0 % | 1 | 36 % / 99 % |
| 0.45 | 86.3 % | 0 | 10 % / 63 % |
| 0.50 | 78.6 % | 0 | 2 % / 20 % |
| 0.55 | 69.0 % | 0 | 0.5 % / 5 % |
| 0.60 | 58.6 % | 0 | 0.1 % / 1 % |

- **Why not 0.363.** That figure is per pair of photos (0.1 % of pairs). A new face is compared with *all* the faces of everyone already known, so
  what matters is the chance that any of thousands looks like a stranger: the table's last columns. A false join costs the owner's trust, a missed one
  costs a click, so the numbers lean to splitting.
- **Joining a person (0.60, margin 0.08).** A new face against everyone else's faces, leave one out: at 0.60, 80.8 % went to the right person, none to a wrong one and
  19.2 % stayed alone (they are grouped later or suggested); at 0.55, 90.8 % right and none wrong; at 0.50, 95.4 % and none wrong. 0.60 was chosen over what the set
  supports because the tail estimate says 0.55 would make about one in twenty faces meet a stranger at least that alike once a library has 10,000 known faces.
- **Grouping (link 0.55, centres 0.50).** Single-link components of the set are 100 % pure from 0.45 up (91.6 % at 0.40, with one group of 11 made of two people) but
  chain strangers in a big library; at link 0.55 the grouping is 100 % pure with 82.1 % pair recall, 35 groups for the 22 people (20 of them of 3 or more faces:
  people split in two rather than joined), and in the shipped rule 20 of 22 people have a group of their own. The centres of two halves of one person's faces are at
  least 0.574 apart, those of two different people at most 0.450, which is where the 0.50 and 0.55 for groups come from.
- **Suggestions (0.45 to the centre of the person).** A face against the centre of a person's other faces, for every face and person: at 0.45 every suggestion was right and
  98.5 % of the right ones were made; 0.40 is also 100 % precise (99.2 %), 0.35 only 90.9 %. The owner answers each, so this is lower than the automatic threshold,
  but a stranger in the list is an annoyance, so it stays at 0.45.

Not measured: children, profiles, masks, ageing over decades inside one person, siblings and twins, and any demographic difference. Those make people split (a miss) and
look-alikes join (the risk the margin and the high thresholds exist for); the owner's tools below are the answer to both.

### Cost of a run

Measured on 30,000 synthetic fingerprints (1,200 identities, 25 faces each, one owner; `cargo test --release -p cyanotype-core --test people big_library -- --ignored
--nocapture`, shared 4-core machine, Postgres in a container): the first run, nothing known, **76 s** (all 30,000 faces grouped into 1,200 people); a later run for 1,500
new faces against 1,200 known people **5 s** (about 3 ms a face). That is one nearest-neighbour query per face against the HNSW index and about 30,000 x 12 edges
in memory (a few MB) plus the fingerprints (15 MB per 30,000 faces): **for 50,000 photos expect two to three minutes for the first run and seconds afterwards**, in the
background and behind everything else. Synthetic identities are easier than real ones (real runs leave more faces unassigned), but the cost is the queries, not the
data. The run reads and writes only the database: no model, no photo, none of the worker's byte budget.

### What the owner can do

All of it is the owner's own session (or API key) and nothing else:

| | |
| --- | --- |
| `GET /assets/people/status` | `{enabled}`: the only People route that answers while the feature is off. |
| `GET /assets/people`, `GET /assets/people/{id}` | `{id, name, hidden, faces, photos, pending, cover}`; `cover` is `{face_id, asset_id, box, preview_url}` (the box is fractions of the preview; the web app crops it with CSS, no new file). Counts and covers are of the photos this session may see (not trashed, not hidden unless the Hidden view is unlocked); a person only hidden photos have is not listed to a locked session. `pending` is how many "Is this X?" suggestions wait for a named, shown person (0 for the others): counted for all the people in **one** query (the centre of each person's faces is an `avg`, each asked the index through a lateral join, same rules and the same 300 nearest faces as the suggestions), so the list does not cost a query per person. |
| `PATCH /assets/people/{id}` | `{name?, hidden?, cover_face_id?}`: rename (null or blank clears), hide, cover. |
| `DELETE /assets/people/{id}` | The person goes, its faces are free (they may be grouped again; to keep someone out of sight, hide them). |
| `POST /assets/people/{id}/merge {into}` | All faces to the other person, which keeps its name unless it has none; "not the first" becomes "not the second". Audited as a count only. |
| `POST /assets/people/bulk {action, ids, into?, name?}` | Several people at once, in one transaction and owner-checked (an id that is not the caller's is a `404` and nothing changes): `action` is `hide`, `show`, `delete` (the same as the single ones; the photos stay) or `merge` (folds `ids` into `into`, one of them, with the single merge's rules; the first name found is taken over if `into` has none; `name`, if sent, is what the person ends up called). Audited as counts only, one entry per merged or deleted person. |
| `GET /assets/people/{id}/faces?limit&cursor` | The faces a cover can be chosen from (`{face_id, asset_id, box, preview_url}`, largest and most confident first, in photos this session may see), `next_cursor` while there are more: the picker of **Change cover**. |
| `GET /assets/people/{id}/photos?limit&cursor` | The person's photos, same items and keyset paging as `GET /assets`. |
| `POST /assets/people/{id}/faces/remove {asset_ids?, face_ids?}` | "Not this person": the faces become unassigned and a rejection is written. |
| `GET /assets/people/{id}/suggestions` | "Is this X?": unassigned faces at least 0.45 like the person's centre, best first, none rejected, none from a photo where the person already has a face. |
| `POST /assets/faces/{id}/assign {person_id}` or `{new: true, name?}`, `POST /assets/faces/{id}/reject {person_id}` | Accept a suggestion or name a face; refuse one. Moving a face from a person rejects it from them. |
| `POST /assets/faces/{id}/not-a-face`, `DELETE` the same | "Not a face" and its undo, see below. `POST` answers `{person_id}`, the person the detection was in (or null). |
| `GET /assets/{id}/faces` | `{items, dismissed}`: the faces in one photo and their people (the faces drawn on the photo in the viewer, and the named people of its Info panel). Faces of hidden people are left out of `items`, and so are detections marked not a face, which are in `dismissed` (`[{id, box}]`) so they can be brought back. |

Every change asks for a new run. Key scopes: reads need a read key, changes a write key (`key_scope_tests`). The web app: **People** in the library's More menu (only when the
feature is on) opens a grid of round faces with name and counts in three sections that are never mixed: the named people, then **Unnamed** (open one to name it), then **Hidden people**, collapsed. A named
person with "Is this X?" suggestions waiting wears a count in the corner of the card ("3 photos to confirm" to a screen reader; nothing at 0, "99+" above that); it is read again
when the page opens, so answering on the person's page updates it. **Select** on the page picks several people for **Merge** (choose who stays and optionally type the name they end
up with, then confirm), **Hide** / **Show** and **Delete** (after asking: the person and the name go, the photos stay). A person's page has the photos in the usual grid and
selection, a round face and the photo count at the top (tap the face for **Change cover**), and a **⋯** menu with Rename (a sheet; blank clears the name), **Change cover** (a paged picker of the person's faces, usable with the keyboard and a screen reader), Hide, Save as album, Search with filters, Merge into, Delete person, selected photos to **Not this person** or **Use as cover**, and "Is this X?" with Yes and No; the Info panel of a
photo lists its named people (see "Faces on the photo"). **Only named, shown people are ever a choice in a menu or picker**: the merge picker, "Who is this?", the
search filter, the names read out of a typed query and the smart-album rule (the server's `named_people` for the query parser and `filterablePeople` in the web app); the People page itself is the one
place unnamed and hidden people are listed. Metrics (`docs/observability.md`): `cyanotype.people.run_ms`, `.assigned`, `.created`,
`.ungrouped_faces`.

### Not a face

A detector finds the odd pattern, reflection or poster that is no face at all. **Not a face** marks such a detection (migration 0031: `faces.not_face`, with a
check that a marked face has no person). It is not "Not this person": that one says whose face it is not and the face goes on being grouped and suggested to
others, this one says there is no face, so the detection is out of everything:

- the grouping run neither groups it nor joins it to a person (`load_ungrouped`, the guarded writes and the first-run request all skip it), and "Is this X?"
  never suggests it;
- every count leaves it out: a person's faces and photos (marking takes the face out of its person, without writing a rejection), the ungrouped faces of the run
  report and the `people.ungrouped_faces` metric, and the suggestions of a person. The scan's own `face_scans.faces` ("faces found") is the detector's count and
  stays as it was;
- a new scan of the photo (a rotate or crop, a new model version) hands the mark to the face that takes the old one's place, like a rejection, and a rotate or
  crop keeps the marked rows while it waits for that scan;
- it is undone by `DELETE /assets/faces/{id}/not-a-face` (the face is an ordinary unclaimed one again, and may be grouped), by **Undo** in the toast that follows the
  mark (which also puts a face that was in a person back in them), and by **Bring back** in the photo's Info panel (all of the photo's marked detections at once). An
  unnamed person left without faces by a mark is removed, like when a face is moved; a named one stays.

It is offered in "Who is this?", in "Is this X?" and, for a named face, as a small button that shows with the face's outline in the viewer. Owner-only and off with
the feature like the rest: nothing about it is in a share, a public response or a recovery manifest.

### Faces on the photo

In the viewer (the owner's own session, People on) the faces of the photo are regions over the picture, drawn in the zoomable layer like the Text panel's boxes, so
they sit on the faces at fit and follow every zoom and pan. A region is a link for a face that has a named person, which opens that person's page, and a button for
any other face, which opens "Who is this?"; both are reached with Tab, outlined on hover and when focused, labelled for a screen reader ("Person A: open their page",
"Unknown face: who is this?"), and open with Enter or Space. Faces of hidden people and detections marked not a face are not drawn. A tap or click is heard by the
viewer's own zoom handler, not by the region (the photo area owns every pointer): a press that pans or pinches never opens anything, and a tap on a face waits out the
double-tap window (about a third of a second) so that a double tap or double click zooms instead of opening it. The Info panel's **People** row lists only the people
who have a name, once each, and has the switch **Show faces on the photo** (outline every face all the time; with Pets on it also outlines the animals and reads **Show faces and pets on the photo**) and, when there are any, **Bring back** for the
detections marked not a face.

"Who is this?" and "Is this X?" show the whole photo (its preview) with the face in question outlined and the rest dimmed, so it is clear which face of a group photo is
meant. "Is this X?" is on a person's page: the face's crop opens it ("See the whole photo") and it has Yes, No and Not a face next to the crop's own Yes and No.

## People in search, albums and bulk actions

A person is one more way into the library. Everything here follows `FACES_ENABLED` and the owner's own people, and none of it is ever visible to
anyone but the owner (see "Privacy": a share link made from a person carries photos, never people).

### The person's page is a timeline

`GET /assets/people/{id}/timeline` is `{total, days: [{day, count}]}`, the person's photos per day, and `GET /assets/people/{id}/photos` also takes
`before` (as `GET /assets` does), so the page is the library's own timeline component over the person's endpoints: month and day headers, the
scrubber, "Select all" without listing ids. The photos are the ones the person's page has always listed (live, **archived ones too**, hidden ones
only with the Hidden view unlocked). The page reads the person's counts every 15 s while it is open and lays the timeline out again when they
change (the worker grouped new photos), unless a selection is open (it waits for the end of the selection).

### The `{"person": id}` scope

A bulk request (`favorite`, `rating`, `tags/apply`, `hide`, `archive`, `trash`, `restore`, `edits`, albums, `shares`) takes
`{"scope": {"person": "<id>"}, "except": [...]}` like it takes `{"album": id}` or `{"search": ...}`: the server resolves the photos inside the
request's transaction, as the person's page lists them. An id that is not the owner's, or one that never existed, is `404` (the same), and so is
every `person` scope while People is off. A `search` scope with a `people` filter is **refused (404) while People is off**, never read as "no filter":
a bulk trash must not widen to the whole library because a switch was flipped.

### "Save as album"

A person's page (the header, or the selection bar for a part of it) and a filter-only search with people in it offer **Save as album**: the album is
created empty (`POST /assets/albums {title}`) and then filled by scope (`POST /assets/albums/{id}/assets {scope: {person}}` or
`{scope: {search: {people, from, ...}}}`), so a person with 4,000 photos is one request and the browser never lists ids. The album is an ordinary
one, a snapshot: it does not follow the person afterwards (a smart album with a People rule does). **The title starts empty and the dialog says
why**: an album's title is shown to everyone it is shared with and is written into the recovery manifest, so it must not be a person's name
by default.

### The People filter of search

`GET /assets/search?people=<id>,<id>` (also `similar` and the `search` scope; at most 10 ids): photos where **all** of the people are, **together** in the
same photo (one `IN (SELECT asset_id FROM faces ...)` test per person, through `faces_person_idx`, joined to the owner's `people` and to the face's own scan
like the person's page, so the filter and the page agree). An id that is not the owner's matches nothing, exactly like an id that never existed (the
answers are identical); a malformed id or more than 10 is `400`. While People is off the parameter is ignored. In the web app: a **People** group in the
Filters sheet (named people who are not hidden, a box to narrow the list, "Photos with all of the chosen people in them"), shown as one chip
("Person A and Person B"), in the address as `people=`, combinable with everything else. The person's page has **Search with filters**, which is how to
get "Person A in 2023" and save it as an album.

**Names in the words of a query.** "Person A and Person B 2023", "beach with Person A", "Person A beach": the parser reads the owner's **named, not
hidden** people with a photo a search can show (the list is read per query, never cached: a rename or a hide counts at once), after dates and
places (so "in Lisbon" stays a place), with these rules (`query_parse.rs`):

- A name counts at the **start** or the **end** of the query, or right after **with, of, and, featuring, plus, including** ("beach with Person A",
  "Person A and Person B"). In the middle of a query with nothing to introduce it, it is just words.
- The **longest name wins** ("Alpha Bravo" over "Alpha"). A name that **two people share is never matched** (and "Delta Echo" is not read as "Delta" plus
  a leftover), names of **fewer than three letters** are not matched, and the same person named twice is one filter (at most 10).
- A single word that is also an ordinary word, a month or season, a preposition, filler or a place the library often has (`COMMON_NAMES`,
  `AMBIGUOUS`: will, rose, grace, may, hope, dog, mom...) counts **only after an introducing word**: "with Sky" is a person, "sky garden" is a garden.
- What was understood is a removable chip (`parsed.chips[].kind = "people"` with `people: [{id, name}]`); its x searches again with `skip=people`,
  which gives the words back. An explicit `people` filter wins over the words (they stay in the query). While People is off nothing is read.
- False positives are possible by nature (a leading first name that is also a book title); the chip says what was understood and one click undoes it.

### Smart albums

Rule `{"field": "people", "ids": [...]}`: **all of these people are in the photo** (1 to 10), in the rule editor as a *People* rule (offered only while People is
on). Saving checks every id is the owner's (`404` otherwise, the same as an unknown id) and that People is on (`404` while it is off). The album stores only
ids, so a rename changes nothing, a deleted person leaves a rule that matches **nothing** (never "everything"), and a merge is not followed (edit the rule). While
People is off a saved people rule matches nothing, in the album, its counts, its bulk scope and its share link. Because ids are the owner's private data, the
**recovery manifest leaves the rules out of a smart album that has a people rule** (`manifest::has_people_rule`): `reindex` restores it as an empty album with
its title. The rules are in the owner's own album responses (they are an owner-only API); public share responses never carry them.

### Cost

The filter is one semi-join per person on `faces_person_idx`: with a person's few thousand faces it is the same shape as a tag filter (measure of "Together" below).
"Together" on a very large library intersects the persons' photo sets (hash semi-join of the smaller one against `assets`), so it is as fast as the rarest
person is rare; the planner may instead walk the timeline index newest first and test each photo when nobody is very rare, which is the plan a tag filter
has too. The parser's one extra query per text search reads the owner's named people (`people_owner_idx`, one `EXISTS` on `faces_person_idx` each).

## Privacy

- **Off by default** (`FACES_ENABLED`, in `.env.prod`). Switch it on deliberately.
- **Data stays in your database.** `faces` and `face_scans` (migration 0029): box and landmarks as fractions of the preview, a score, the fingerprint
  (`halfvec(128)`, or `halfvec(512)` with an opt-in recognizer, migration 0039); `people`, `face_rejections` and `people_runs` (migration 0030); `faces.not_face` (migration 0031). **A name you give a person is personal data too**, about the person and
  about you: it is stored in `people.name`, shown only in your own session, and never written to the bucket, the audit trail or a log. No model is called
  over the network: the models run in the worker process (SFace and YuNet are baked into the worker image; the opt-in recognizers are downloaded **once**, see "Better recognizers, opt in": that request carries no
  photo, face or name, and nothing else leaves the machine).
- **Deleted with the photo.** A permanent delete (`apps/assets/src/purge.rs`) removes the photo's face rows in the same transaction as
  the photo; the foreign keys cascade from `assets` and from `users` too, so deleting an account removes its faces.
  A rotate or crop forgets the photo's scan and the faces nobody decided about (their positions are wrong for the new picture) and scans it again; faces you put in a person wait for the new scan to hand them over. A person you named stays when its photos are purged; an unnamed one left without a face goes.
- **Owner-only, never shared.** Share links, the public pages, downloads, the recovery manifests (`manifest/`) and the CLI import never include faces,
  people or names (a test creates a share of a photo with a named person and searches every public response; another makes an album from a person with
  "Save as album", shares it, and searches every public response, the owner's album and share lists and the recovery manifest for names, person ids and
  face ids). The People routes are for the signed-in
  owner (`404` for anyone else's ids and while the feature is off), and a photo in the Hidden view (or a person only hidden photos have) is invisible to a session that has
  not unlocked it. A recovery from the bucket (`cyanotype reindex`) does not bring faces or people back: **names and corrections are not in the
  recovery manifests either**, so they are lost with the database if it is lost and not backed up (the Postgres dumps do hold them). Faces are found again from the previews when the
  feature is on.
- **One command removes everything.** `cyanotype faces delete [--email ADDRESS] --apply` deletes every face, every person (names included), every "not this
  person" decision, every scan record and every queued or finished `faces` job, for one account or for all. The dry run counts faces, people, decisions, scan
  records and jobs. Deleting an account removes its faces and people with it, a permanent delete of a photo removes its faces and their decisions. It is a dry run (counts only) without `--apply`; it touches nothing else.
  Switch `FACES_ENABLED` off and restart the worker first, or the sweep starts scanning again. Run it where `migrate` runs
  (`docs/deploy.md`: `dc run --rm reindex faces delete --apply`, the one-shot that runs the CLI image).
- **Owner-only progress.** `GET /assets/processing` has a `faces` entry (photos scanned, faces found, queued, running, failed, percent) for the
  caller's own library, only while the feature is on.
- Face recognition has known weaknesses across skin tones, ages and photo conditions (see the limits below). Treat the fingerprints as a way to
  propose groups for a person to confirm, never as an identification.

## Models, licences and provenance

The rule: only models whose weights may be redistributed inside our Docker images. Every licence was read from the model repository's own
files at the pinned commit.

| Model | Used for | Licence | Source (primary) |
| --- | --- | --- | --- |
| **YuNet** (`face_detection_yunet_2026may.onnx`, 0.2 MB, dynamic input size) | finding faces and five landmarks | **MIT** (Shiqi Yu): "All files in this directory are licensed under MIT License" | `opencv/opencv_zoo` commit `26cc381e4d2594bb9f47a26eb8fd96c94a13660d` (2026-05-22), `models/face_detection_yunet/{README.md,LICENSE}`; weights through the repository's Git LFS (the pointer's oid is the sha256 pinned in `models/faces.lock`) |
| **SFace** (`face_recognition_sface_2021dec.onnx`, 37 MB, 128 dimensions) | fingerprints | **Apache 2.0** (Yaoyao Zhong): "All files in this directory are licensed under Apache 2.0 License" | `huggingface.co/opencv/face_recognition_sface` at `3d7082438a6e4551e840c9b2bb60b71e8da4b524` (the OpenCV Zoo's own mirror, 2025-06-20), `README.md` and `LICENSE` |

Both are pinned by exact URL and sha256 in `models/faces.lock`, fetched by `scripts/fetch-models.sh`, verified, and installed with their licence texts
(`LICENSE-yunet.txt`, `LICENSE-sface.txt`) in the worker image under `/opt/cyanotype/models/faces/`, as both licences require. Both are older than 14 days.

The two **opt-in** recognizers are not in that table because they are not in the repository, the images or the lock file: see "Better recognizers, opt in".

**A caveat the licence files cannot settle.** The licences cover the weights and files in those directories. The networks were trained on public
research datasets (YuNet on WIDER FACE; SFace on CASIA-WebFace, VGGFace2 or MS-Celeb-1M, the SFace repository says all three were used for its paper's
experiments, and does not say which produced the OpenCV Zoo's file), and those datasets have their own terms, which we cannot verify or grant. The
OpenCV Zoo licenses the weights it ships under MIT and Apache 2.0 and OpenCV ships them in products; if that residual risk matters for your use,
read the datasets' terms before enabling the feature in a commercial setting.

**Considered and excluded**

| Candidate | Why not |
| --- | --- |
| InsightFace pretrained models (`buffalo_l`, `buffalo_s`, `antelope`, SCRFD, ArcFace R50/R100, ...) | **Not shipped and not the default**, by the rule above: "The training data containing the annotation (and the models trained with these data) are available for non-commercial research purposes only", and the same for the downloaded models (`deepinsight/insightface` README, "License"). The code is MIT; the weights are not. The two ArcFace recognizers (`w600k_mbf`, `w600k_r50`) are **offered opt-in**, downloaded at run time by the person who runs the worker, never redistributed by us: see "Better recognizers, opt in". The SCRFD detectors, ArcFace R100 and the rest are not offered (YuNet is the detector and stays the baked-in one). |
| ONNX Model Zoo ArcFace (`arcfaceresnet100-8`, `-11-int8`) | The repository is Apache 2.0, but the weights are InsightFace's models trained on refined MS-Celeb-1M (the README names it): the weights' own terms are unclear, so excluded. Also 249 MB (63 MB int8), too big for the worker. |
| SFace int8 (same repository and licence as SFace) | Measured below: slower here (90 ms against 25 ms a face) and less accurate. |
| ArcFace as the *default* | It is more accurate (below) but its weights cannot go in an image or be a default; an install that does not opt in is unchanged. |

## Better recognizers, opt in

SFace is the default and stays it: an install that sets nothing runs exactly what it ran before. Two more accurate recognizers can be switched on, both ArcFace networks trained on
WebFace600K and published by InsightFace as `w600k_mbf.onnx` (MobileFaceNet, 14 MB, `buffalo_s`) and `w600k_r50.onnx` (ResNet-50, 174 MB, `buffalo_l`). The detector is still YuNet, from the image.

| `FACES_RECOGNIZER` | Network | Weights | Fingerprint | Time per face (1 thread) | Memory (loaded, after scanning) | TAR at FMR 1e-3 on the public set (as found / face 32 px / 24 px) |
| --- | --- | --- | --- | --- | --- | --- |
| `sface` (default) | SFace | 39 MB, in the image, Apache 2.0 | 128 | 36 ms | 66 MB, 113 MB | 95.8 % / 92.7 % / 77.9 % |
| `arcface-mbf` | ArcFace MobileFaceNet | 14 MB, downloaded | 512 | 16 ms | 50 MB, 105 MB | 99.1 % / 96.7 % / 90.3 % |
| `arcface-r50` | ArcFace ResNet-50 | 174 MB, downloaded | 512 | 180 ms | 285 MB, 311 MB | 100 % / 100 % / 99.1 % |

(Measured on a shared dev box, see "Bake-off" and "Cost: time and memory"; a 2 vCPU VPS is slower. The 24 px column is faces the detector can barely find: it says how much a small face costs,
not that such faces are fingerprinted, the job's minimum is still 32 px.) What they buy: fewer people split in two and fewer look-alikes joined, most visibly for small and for older photos.
What they cost: MobileFaceNet nothing worth speaking of (it is faster than SFace); ResNet-50 about five times the CPU time of SFace per face, about twice per photo (243 ms against 121 ms median, with the detector), and roughly **200 MB more memory** while it works.

Admins can see which recognizer is running, whether its weights are in place, the library's scan progress and the worker's last download error in **Admin > Health > Face recognition**
(read only; `docs/admin.md`, "Health"), and while SFace is active that card suggests this change with the lines to copy. The setting stays in the env file.

### The licence, in plain words

InsightFace's models are published for **non-commercial research purposes only** (`github.com/deepinsight/insightface#license`: "The training data containing the annotation (and the models trained with these data)
are available for non-commercial research purposes only"). We are not lawyers and this is not legal advice, but it means: do not use them in a product or service you sell or operate for others, or inside a
business. Whether running them on your own family's photos counts as research is for you to judge. Because of that:

- **Nothing of InsightFace is in this repository or in any image.** The weights are downloaded by *your* worker, on your request, from a third-party mirror.
- Choosing one needs **`FACES_ACCEPT_INSIGHTFACE_LICENSE=1`** as well as `FACES_RECOGNIZER`. Without it the worker and the assets service refuse to start, and the message says so and names the variable.
  An unknown value of `FACES_RECOGNIZER` stops them too (also while `FACES_ENABLED` is off).
- The default (`sface`) is unchanged and needs neither.

### Switching on, and what the download does

1. Set `FACES_RECOGNIZER=arcface-mbf` (or `arcface-r50`) and `FACES_ACCEPT_INSIGHTFACE_LICENSE=1` for the **worker and the assets service** (the compose files pass both), and restart them.
2. The worker does not fetch anything at start. The first time the faces job has work and the model is needed, it downloads `recognition/model.onnx` of Immich's Hugging Face mirror of the InsightFace
   pack (`immich-app/buffalo_s` at commit `0ff1751885575e62e084dff70549ce24a11fa5dc` for MobileFaceNet, `immich-app/buffalo_l` at `d09715916a0778919a770c343533641e250b8699` for ResNet-50, both 2025-03-15) into `FACES_DOWNLOAD_DIR`
   (default `/var/lib/cyanotype/models/faces`, the `faces_models` volume of the compose files: empty until you opt in, and writable by the worker's user). The download goes to a temporary name, is hashed as it arrives and is renamed into place
   only when its length and sha256 are the pinned ones (`apps/worker/src/face_download.rs`: sha256 `9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f` for MobileFaceNet, `4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43` for ResNet-50). Those are byte for byte the files of the InsightFace v0.7 release
   zips that the bake-off measured. A verified file is reused by every later start (it is hashed once per process); a file that does not match is replaced, never loaded.
3. If the download fails (no network, the mirror is down, a wrong file) the worker **logs an error and tries again later** (after 1, 2, 4 ... up to 15 minutes), counts `faces.model_unavailable`, and goes on with everything else: it
   happens before a face job is claimed, so no job loses an attempt and nothing else waits. Photos simply stay unscanned until it works. A host that cannot reach `huggingface.co` can put the verified file in the
   directory itself (named `arcface-mbf.onnx` or `arcface-r50.onnx`).
4. The sweep finds every photo the new model has not scanned and queues it at backfill priority, so the whole library is scanned again, in the background behind everything else.

### What the owner sees while it switches

Nothing is thrown away and nobody has to do anything. Decisions are carried from each photo's old faces to its new ones as the photo is rescanned (by box overlap: the detector is the same, so the boxes are the same).
The test `switching_the_recognizer_keeps_every_decision_and_switching_back_half_way_loses_none` (`crates/cyanotype-core/tests/people.rs`) checks, after every single photo, that the owner's view is identical to before: the same people with the same names and
counts, every face's person and who put it there (`user` stays `user`), "not this person" rejections, "Not a face" marks and chosen covers; and
`switching_to_an_opt_in_recognizer_rescans_and_keeps_the_owners_decisions` (`apps/worker/src/faces.rs`) does the same with the real YuNet, SFace and MobileFaceNet networks on a portrait.

- **Right away:** the People page, names, counts, covers and the faces drawn on a photo are as before: they are read from the old faces until a photo has been rescanned, and from the new ones after.
- **While the library is rescanned** (about the time of the first backfill: hours for a big library, see "Cost"): "Is this X?" suggestions and the count of them on a person's card come from faces the new model has scanned, so they are **thin or absent at the start
  and fill in as the scan proceeds**; a photo uploaded meanwhile is scanned by the new model, and can only join a person through the faces already rescanned; people the grouping run would have made from unassigned faces appear when enough of them are rescanned. Existing people do not
  look emptier: nothing is counted twice and nothing is dropped. Automatic assignments the old model made are carried over as they were (the new model does not re-judge them: a wrong one is fixed with "Not this person" as always).
- **When every photo is covered**, the worker removes the old model's rows (the next sweep, within 15 minutes) and the data of the old model is gone. Its fingerprints are not kept anywhere else.
- **A face without a fingerprint** (under 32 px) is carried over by its box the same way.
- **Switching back** (set `FACES_RECOGNIZER` to `sface` or unset it) is the same thing the other way: SFace is used again from the image, the library is scanned again, the decisions follow. It also works **half way**: if you go back before the library is
  covered, the photos the second model already took are scanned again by the first, and decisions come back with them (the test above does exactly that; without the fix that came with this feature a half-way switch back would have pruned the rows that held them).
- **Cost of the double:** a second set of fingerprints exists until the old ones are pruned (512 half-precision numbers is 1 KB a face, with its index, against 256 B for SFace), and the CPU time of one more backfill.

Not verified: a real library, with real faces and real names, through a real switch and back. The transition was tested with the grouping code and the three networks on public photos and with synthetic fingerprints, not in a running deployment.

## Small faces, opt in

`FACES_SMALL_FACES=1` (worker and assets service, default `0`; `1`, `true`, `yes`, `on` or `0`, `false`, `no`, `off`; anything else stops both services at start, like `FACES_RECOGNIZER`) makes the worker look for faces that are
too small for the preview. It is a **second pass over the original**, after the normal `faces` job of the photo and behind everything else; with it off nothing here runs, and nothing was added to a photo.

### What it does

1. When no `faces` job can be claimed (and no foreground job is runnable), the faces loop, under the same one-at-a-time permit as every model, takes the next photo whose scan has not been through
   the pass (`face_scans.small_version` is not `SMALL_VERSION`; there is no queue: that query is the backfill, the switch-on and the catch-up after a lost result at once). A photo is looked at once.
2. It does **not** read the preview. It downloads the original and decodes it into a *working picture*: upright, reduced by the largest step the decoder can do without ever holding the full-size picture, **at most 4096 px on the long
   edge and 12.6 MP** (36 MB of RGB). Per format, below. Photos whose long edge is under 2160 px (1.5 times the preview) are not read at all: the preview already has most of their pixels.
3. The detector (the same YuNet, the same score threshold 0.7) runs over the working picture in **overlapping tiles of 960 x 960 px** (192 px shared), never over more than one tile, so its input tensor is the same 11 MB whatever the photo's size. A
   box that touches a tile's inner edge is cut and dropped (the overlap guarantees that another tile holds the whole face, up to 192 px), the rest are merged by non-maximum suppression in the working picture's coordinates.
4. The result is compared with the faces the preview pass stored (`cyanotype_faces::tiles::plan_merge`): a box that overlaps a stored face (IoU at least 0.3, or mostly inside it) **is that face**. A stored face that has a fingerprint is left as it is.
   A stored face **without** one (it was under 32 px in the preview) gets the new box, landmarks and fingerprint **in its own row**, so its person, rejections, cover and "Not a face" stay with it. A box that matches nothing is **added** as a new face, but only
   if it scores at least 0.8 (the preview pass keeps 0.7: native pixels show more texture to be fooled by) and can be fingerprinted. Nothing is ever replaced or removed, and the total stays at the 64 faces a photo is capped at.
5. **The minimum size is in the pixels the fingerprint is made from.** A face must be at least 32 px on its shorter side *in the working picture* (`TileConfig::min_face_px`), and the 112 x 112 crop is warped from the working picture itself, not from the
   preview: a face that is 20 px in the preview is 42 px in a 3000 px working picture of a 6000 px photo. Nothing gets a fingerprint from fewer pixels than the preview pass needs.
6. Coordinates are fractions of the picture, as everywhere else: the working picture is the same upright picture as the preview at another size, so fractions of one are fractions of the other (tests: `the_working_picture_is_upright_like_the_preview`, and the end-to-end test below).

**Edited photos are skipped, with a note.** A rotate, straighten or crop makes the preview a rendition of the *edited* picture, so a face found on the original would have to be carried through the same steps (turn, straighten with its zoom, crop), which is the
recipe's decode (`handlers::decode_for_recipe`), a second code path to keep right. The pass records `small_note = 'edited: ...'` and leaves such photos to the preview pass. (The "edited copy" JPEG, up to 4096 px, would be a usable source; not done.)

### Where it is recorded, and what flipping the setting does

Not a new model version: `face_scans` gets `small_version`, `small_faces` and `small_note` (NULL: not done; a note: it did not look, and why), and `faces` gets `small` (true for a face the pass found or gave a fingerprint to). Migration 0041 only adds columns.
That choice is the one that keeps the rest right:

- **A bump of `VERSION` or a new model would rescan every photo with the normal pass** (and delete the previous model's rows when it finished). Here the normal scan is untouched, so **switching the setting on or off never rescans a preview**.
- `faces::store` (a normal scan: a new model, a new `VERSION`, a rotate or crop) replaces *all* the photo's faces of the model, the small ones too, carries the owner's decisions to the new faces by fingerprint or box as it always did, and **clears the photo's `small_version`**, because the faces the
  pass added to are gone: the pass then runs again for that photo. A face the owner decided about (a person, a rejection, a cover, "Not a face") that the pass had found and the new preview scan does not find again **is not dropped**: it stays as a face of the new model, at the same place, without a fingerprint and with its decisions
  (`Earlier::keep_small`), and the pass gives it its fingerprint in the same row (a model switch must not cost anyone what they said about a small face). After a rotate or crop the place is the old picture's, so that is the one case where such a face is not kept (`forget_and_requeue` clears the mark).
- `store_small` only writes if the photo still has the scan it started from, no recipe and is not being deleted; otherwise it writes nothing and the photo is simply visited again.
- **Switching on** on a scanned library: the pass visits every scanned photo, in the background. **Switching off**: nothing new is read; what was found stays, and People keeps working with it. A normal rescan removes them from the photos it rescans.
- To **remove** what it found (only the faces nobody decided about; the rest were put in a person, rejected or marked by the owner and stay):

  ```sql
  BEGIN;
  DELETE FROM faces f WHERE f.small AND f.person_id IS NULL AND NOT f.not_face
    AND NOT EXISTS (SELECT 1 FROM face_rejections r WHERE r.face_id = f.id)
    AND NOT EXISTS (SELECT 1 FROM people p WHERE p.cover_face_id = f.id);
  UPDATE faces SET small = false WHERE small;
  UPDATE face_scans SET small_version = NULL, small_faces = NULL, small_note = NULL;
  COMMIT;
  ```

  (A stored face that the pass had given a fingerprint is deleted with it, box and all, until the next normal scan of that photo; unnamed people left empty are removed by the next grouping run.) With the setting still on the pass would visit the photos again: switch it off first.
  `cyanotype faces delete` removes everything, as before.

### Memory: a known bound, reserved before the work starts

Everything is decoded by the existing, measured reduced decoders (`apps/worker/src/media.rs`, `docs/build.md` "Memory budget"), or the pass does not read the photo. `faces_small::plan` reads headers only and chooses, per file:

| Format | What the pass does | Largest working picture | When it does not read the photo (and records why) |
| --- | --- | --- | --- |
| JPEG (baseline, 8-bit) | IDCT-scaled decode at 1/1, 1/2, 1/4 or 1/8 (`jpeg-decoder`); a plain decode only when the photo has at most 12.6 MP | 12 MP: whole (4000 px). 24 MP: 3000 px (1/2). 48 MP: 4000 px (1/2) | a **progressive** JPEG over 12.6 MP (it keeps every coefficient: the scaled decode of 24 MP is estimated above the plain one, which would make the full-size buffer), an arithmetic-coded, lossless or 12-bit JPEG over 12.6 MP, or any decode estimated over 128 MB |
| HEIC / AVIF grid (iPhone) | tile by tile into a box-averaged buffer (`heif::decode_tiled`, libheif tile calls) | 12 MP: whole (4032 px). 48 MP: 2688 px (the averaging buffer is 12 bytes a pixel of the output when it reduces, so 4032 px would need 146 MB) | the estimate over 128 MB |
| HEIC / AVIF, one picture (no grid) | libheif decodes it whole (6 B/px) | only at most 12.6 MP | anything bigger: no region decode exists for it |
| PNG (not interlaced) | row by row, averaged down as it arrives | 3000 px for 24 MP | interlaced PNG and WebP over 12.6 MP (they need the whole picture) |
| RAW | the camera's **embedded JPEG** (what the preview is made from), reduced like a JPEG; the sensor data is never developed | whatever the embedded JPEG gives (cameras write 1.6 MP to full size) | embedded JPEG under 2160 px on the long edge (the one RAW sample at hand, a Nikon 1 J2, is such a case), or none |

The job **reserves its bound from `WORKER_MEMORY_BUDGET_MB` before it decodes** and waits for it like any heavy job (`MemoryBudget::reserve`, first come first served; two jobs never wait on each other, the provisional reservation is released first). First the usual `2 x the original + 48 MB` for the download,
then, once the headers say what is needed (`faces_small::reserve_bytes`):

```
48 MB (allowance) + max( original + decoder estimate + working picture      <- decoding
                       , working picture + tile (3 + 12 + 65 bytes per tile pixel = 74 MB for 960 x 960) + recognizer extra )   <- searching
```

the original is dropped between the two. The recognizer extra is 0 for SFace and MobileFaceNet and 200 MB for ResNet-50 (the same 200 MB `R50_TRANSIENT_BYTES` adds to a normal job). The decoder estimate is capped at 128 MB and the working picture at 36 MB, so **for a 10 MB original the job
holds at most about 220 MB of the 640 MB budget, and about 420 MB with ResNet-50**; if the whole would not fit the budget the photo is recorded as skipped (`no decode of this file fits the memory bound`), never attempted.

**Measured** (`faces_small::tests::measure`, one file per process, release build, SFace, one thread; synthetic files of the sizes in the first column, so no faces: the search runs, the recognizer does not). "Cold" is a worker that has loaded its models but not run anything yet, so the
runtime's first tile activations are in the growth; "warm" one that has. Growth of the process's peak resident memory (`VmHWM`) over its resident size with the original already in memory, against what the job reserves for it **without the original and without the 48 MB allowance**
(`reserve_bytes` minus both) and with the allowance:

| Original | Decoder | Working picture | Peak growth, decode alone | Whole job, warm / cold | Reserved, minus the original and the allowance | Reserved, minus the original |
| --- | --- | --- | --- | --- | --- | --- |
| JPEG 24 MP | `jpeg_scaled` | 3000 x 2000 | +27 MB | +34 / +94 MB | 84 MB | 132 MB |
| JPEG 12 MP | plain, whole | 4000 x 3000 | +37 MB | +35 / +104 MB | 102 MB | 150 MB |
| JPEG 48 MP | `jpeg_scaled` | 4000 x 3000 | +60 MB | +52 / +116 MB | 109 MB | 157 MB |
| PNG 24 MP (45 MB file) | `png_streamed` | 3000 x 2000 | +87 MB | +87 MB (cold) | 109 MB | 157 MB |
| HEIC grid 12 MP | `heif_tiled` | 4032 x 3024 | +39 MB | +106 MB (cold) | 115 MB | 163 MB |
| HEIC grid 48 MP | `heif_tiled` | 2688 x 2016 | +84 MB | +84 MB (cold) | 123 MB | 171 MB |
| RAW, embedded JPEG 24 MP | `raw_preview` | 3000 x 2000 | +53 MB | +104 MB (cold) | 84 MB | 132 MB |
| RAW, embedded JPEG 12 MP | `raw_preview` | 4000 x 3000 | +62 MB | +115 MB (cold) | 109 MB | 157 MB |

The reservation (last column, which is what the job holds beyond its original) is above the measured peak in every row, by 28 to 87 MB (without the allowance it would not be: that is the allowance's reason, a cold first tile is 66 to 70 MB beyond the working picture, which is why a tile is budgeted at 80 bytes a pixel). Decode peaks are also a regression test that needs no model
(`apps/worker/src/memcal.rs`, `small_faces_decode_stays_inside_what_the_job_reserves`). A worker that scans photos at all already holds the runtime's arenas, which a 960 px tile does not outgrow (a 1440 x 1088 input is bigger): in the steady state **the pass adds no resident memory to the worker, only
what the job reserves and returns**.

### What it finds: measurements

Synthetic, and what that means: the faces are real (cut from public-domain portraits), the pictures they sit on are not (smooth coloured backgrounds with noise, no motion blur, no JPEG, no occlusion, no other faces). They measure how much resolution is worth, not how a family library behaves.

`cargo test --release -p cyanotype-faces --test bakeoff small_faces -- --ignored --nocapture` (setup as for the bake-off; `FACES_SMALL_CANVASES` sets the canvases per size, 6 by default, `FACES_THREADS` the threads, 1). The same synthetic canvases as the small-face test
above, but at the size of an original: the portraits' faces (at up to 2400 px, 108 sharp faces) are shrunk to a face of 8 to 32 px **in the 1440 px preview** (that is 33 to 133 px in a 6000 px original), six to a canvas, on a random coloured background.
Each canvas goes through the preview pass (resize to 1440 px, YuNet at 1280, as today: "A") and then the tiled pass over the working picture the worker would decode for an original of that size ("A+B": 6000 x 4000 is decoded at 3000 px, 4000 x 3000 whole, 8000 x 6000 at 4000 px).
"det" is the share of pasted faces that some box overlaps (IoU at least 0.3); "fp" the share that also has a fingerprint; "usable" the share whose fingerprint is within the recognizer's same-person threshold of the fingerprint of the same face at full size
(0.363 SFace, 0.27 MobileFaceNet, 0.25 ResNet-50: the numbers of `people_math`). 36 faces a row.

**6000 x 4000 (24 MP), preview 1440 x 960, working picture 3000 x 2000 (2.1x the preview), 12 tiles; per photo 187 ms preview pass, 956 ms tiled pass (contended)**

| face px in the preview | det A | det A+B | fingerprint A | fingerprint A+B | usable A (SFace) | usable A+B SFace | MobileFaceNet | ResNet-50 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 8 | 0% | 0% | 0% | 0% | 0% | 0% | 0% | 0% |
| 10 | 8% | 8% | 0% | 0% | 0% | 0% | 0% | 0% |
| 12 | 28% | 28% | 0% | 0% | 0% | 0% | 0% | 0% |
| 16 | 53% | 94% | 0% | 89% | 0% | 86% | 89% | 89% |
| 20 | 75% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 24 | 89% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 32 | 97% | 100% | 53% | 100% | 53% | 100% | 100% | 100% |

**4000 x 3000 (12 MP), preview 1440 x 1080, working picture 4000 x 3000 (2.8x the preview), 20 tiles; per photo 213 ms preview pass, 1399 ms tiled pass (contended)**

| face px in the preview | det A | det A+B | fingerprint A | fingerprint A+B | usable A (SFace) | usable A+B SFace | MobileFaceNet | ResNet-50 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 8 | 0% | 0% | 0% | 0% | 0% | 0% | 0% | 0% |
| 10 | 11% | 11% | 0% | 0% | 0% | 0% | 0% | 0% |
| 12 | 28% | 89% | 0% | 86% | 0% | 83% | 86% | 86% |
| 16 | 53% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 20 | 75% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 24 | 86% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 32 | 94% | 100% | 58% | 100% | 58% | 100% | 100% | 100% |

**8000 x 6000 (48 MP), preview 1440 x 1080, working picture 4000 x 3000 (2.8x the preview), 20 tiles; per photo 253 ms preview pass, 1630 ms tiled pass (contended)**

| face px in the preview | det A | det A+B | fingerprint A | fingerprint A+B | usable A (SFace) | usable A+B SFace | MobileFaceNet | ResNet-50 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 8 | 3% | 3% | 0% | 0% | 0% | 0% | 0% | 0% |
| 10 | 6% | 6% | 0% | 0% | 0% | 0% | 0% | 0% |
| 12 | 36% | 89% | 0% | 83% | 0% | 83% | 83% | 83% |
| 16 | 44% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 20 | 69% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 24 | 92% | 100% | 0% | 100% | 0% | 100% | 100% | 100% |
| 32 | 97% | 100% | 56% | 100% | 56% | 100% | 97% | 100% |

What the tables say:

- **The pass pays where the preview cannot fingerprint**: a face of 16 to 24 px in the preview (1.1 to 1.7 % of the long edge) gets a fingerprint in 89 to 100 % of the cases (none before: under 32 px there is none), and the fingerprint matches the same face at full size within the recognizer's threshold
  for all three recognizers (86 to 100 %). A face of nominal 32 px, which the preview pass fingerprints for only 53 to 58 % of the cases (its box comes out a little under 32 px), gets one for 100 %, from more pixels.
- **It cannot reach the smallest**: a face needs 32 px in the working picture, so the limit is 32 / (working picture / preview): **15.4 px in the preview for a 24 MP JPEG (3000 px working picture), 11.5 px for a 12 MP JPEG or a 48 MP one (4000 px), 17 px for a 48 MP HEIC grid (2688 px)**.
  Under that there is no gain: 8 to 12 px faces (1 % of the long edge or less) stay as they are, found by the preview pass in 0 to 36 % of the cases and never fingerprinted. A 24 MP JPEG gets no better than 3000 px because there is no cheaper way to read it (below).
- **Extra boxes on the synthetic canvases: none** (0.00 per canvas, preview pass and both together). On real clutter, which the canvases are not: the 108 portraits with their main face painted over (original of 3000 or 4000 px, upscaled from at most 2400 px, so smoother than a camera's pixels:
  this under-counts), the preview pass found 0.10 faces a photo (bystanders and false boxes), the tiled pass **added 0.01 a photo at 3000 px and 0.04 at 4000 px** (one photo in a hundred, one in twenty-five), and gave 0.01 more a fingerprint. Whether those are false or unnoticed bystanders was not looked at one by one.
  The new-face score of 0.8 (against 0.7) and the 32 px minimum are what keep that low. **A library of real photographs, with crowds, patterns, statues, posters and trees at native resolution, was not measured**; the owner's "Not a face" button is the remedy for what gets through.
- Detection and fingerprint figures for the three recognizers differ by at most 3 points here: the pass makes the face bigger, and every recognizer is good at 40 px and more (the table "Small faces and detector input size").

### What it costs

Time per photo, measured on a shared 4-core development machine **while its load average was 11 to 15** (so about twice what a quiet one takes; the preview pass measured 150 ms a photo here against 75 ms in "Cost: time and memory"), release build, one thread, SFace:

| Original | Decode | Search (tiles) | Tiles | Fingerprints |
| --- | --- | --- | --- | --- |
| JPEG 24 MP | 0.17 s | 0.8 to 1.2 s | 12 | 30 to 70 ms each, SFace (180 ms, ResNet-50) |
| JPEG 12 MP | 0.2 s | 1.1 to 2.0 s | 20 | |
| JPEG 48 MP | 0.5 to 0.8 s | 1.2 to 1.7 s | 20 | |
| PNG 24 MP | 0.5 s | 0.6 s | 12 | |
| HEIC grid 12 MP | 0.9 to 1.4 s | 1.0 to 2.5 s | 20 | |
| HEIC grid 48 MP | 4 to 6 s | 1.0 s | 12 | |
| RAW (embedded JPEG 24 MP) | 0.4 s | 1.5 s | 12 | |

A tile is 40 to 75 ms (a 960 x 960 input; a 1440 x 1080 preview takes 75 ms on a quiet machine). On top: the download of the original (8 MB: tens of milliseconds from a local bucket, a few hundred from a remote one) and the store. On a tiled benchmark of the 130 portraits at 3000 px the median
was 0.9 s a photo (12.5 tiles, with merge and fingerprints; `examples/bench.rs --small-edge 3000`), with ResNet-50 0.87 s: the tile search is the same whatever recognizer follows it.

*Backfill of 50,000 photos.* Photos under 2160 px on the long edge and edited ones cost a database write; the rest cost about **1 to 1.5 s each** on a quiet 4-core machine (a phone's 12 MP JPEG or HEIC is the common case: 20 tiles), **2 to 3 s on a shared 2 vCPU VPS at one thread**. That is **about 1 to 2 days of background time
for 50,000 photos** (against 3 to 5 hours for the normal faces backfill: the pass is about ten times its cost), behind uploads, search indexing and everything else, and it only starts once the normal backfill has finished. `WORKER_FACES_THREADS=2` takes about 30 % off. A new upload costs one such second after its normal job. Not measured: a real 50,000-photo
library, or the production VPS; these are scaled from per-photo timings on a loaded machine.

*Memory.* The job reserves **at most about 220 MB of the 640 MB budget for a 10 MB original** (48 MB allowance + original + 128 MB decoder estimate + a 36 MB working picture; the table above shows what typical files reserve: 135 to 205 MB with the original) against 96 MB for a normal faces job; with ResNet-50 add the same 200 MB a normal job adds
(about 420 MB). While it runs, other jobs get the rest and wait when it is not enough (`worker.memory_budget.waits`); it runs only when no foreground job is runnable, so uploads are not held up behind it for long, but one that arrives meanwhile and needs a lot (a 100 MP progressive JPEG) waits for it to finish.
**`WORKER_MEM_LIMIT` does not need raising for SFace or MobileFaceNet: keep 1280m.** The pass adds no resident model and its reservation comes out of the budget the limit was sized for. **With ResNet-50 the advice that was already there stands (1536m)**, and the pass makes it matter more: reserve 420 MB of 640 MB while it runs. Not measured: the whole worker at its
limit with this pass, ResNet-50, the search models and an upload burst together.

### Who should turn it on

**Turn it on** if your photos have people who are small in the frame: groups, events, weddings, school and sports photos, travel photos with family in front of a view. There it takes faces of 1.1 to 2 % of the long edge, which the People page never saw or saw without a fingerprint, to the same footing as the rest, and the owner's questions
("Is this X?") reach them. **Leave it off** (the default) for a library of portraits and phone selfies, for a small VPS you do not want busy for a day or two, or until you have looked at what People does with the faces it already has: small faces are the ones the recognizer is least sure about (the 24 px column of "Better recognizers, opt in"), the pass gives a fingerprint
only from 32 px, and more faces means more suggestions to answer. A first look at its effect is cheap: switch it on, watch the Admin > Health card ("Small faces": photos searched, faces added, photos skipped), and look at a few photos with many people.

### What it does not fix

- Faces smaller than 15 px in the preview of a 24 MP JPEG (11 px for 12 MP), faces that are blurred, turned away, in profile, masked or behind sunglasses: the detector's limits and the recognizer's, only moved down a little.
- Photos that are **edited** (rotated, straightened, cropped), photos under 2160 px, and the files the table says are not read: progressive and unusual JPEGs over 12.6 MP, a non-grid HEIC or a WebP over 12.6 MP, interlaced PNG over 12.6 MP, RAWs whose embedded JPEG is small (the sensor data is never developed). A 24 MP JPEG is searched at 3000 px, not at its own 6000: there is no
  region or strip decode for it in `jpeg-decoder` or `image`, and a full decode is the 72 MB RGB buffer this pass does not make.
- Live Photo and video frames, faces in a photo's other renditions, other people's photos, and the grouping itself: the thresholds were calibrated on faces at 32 px and up, which these are; a face the owner has already named is the more reliable anchor.
- False boxes on real clutter were measured only on 108 portraits with their face painted over (above); a real library may differ.

## Bake-off

### The evaluation set

No face-verification set with identity labels that clearly permits redistribution and this use was found: the usual ones (LFW, CelebA, VGGFace2,
CASIA-WebFace, IJB, UTKFace) are research-only, have no licence statement, or are collections of photos from news and Flickr whose copyright
stays with the photographers. So the set is self-assembled from Wikimedia Commons files that the Commons page itself marks **Public domain**
(160 files, mostly works of the US federal government, and photographs old enough to be out of copyright) or **CC0** (6 files):

- `crates/cyanotype-faces/tests/eval/faces.tsv` lists 130 photos of 22 public figures (4 to 8 each; the person column is an anonymous label), with
  the Commons page id (no titles or URLs, which contain names) and licence of each. The files are the **original uploads** (not thumbnails), pinned by sha256;
  `scripts/fetch-face-eval-set.sh [DEST]` looks each page id up on the Commons API, then downloads and verifies the files (default `models/face-eval`, 120 MB).
- How it was made: Commons categories of about 60 people were walked (files whose title contains the person's name and whose licence field is
  public-domain or CC0), the candidates were run through YuNet, and photos with one clear, large face were kept. **The category labels turned
  out to be wrong for about one photo in five** (a namesake, a relative, a coin, a caricature, a painting), so every photo was looked at on contact
  sheets and the ones that were not the person were removed (by eye, not by any model's score), together with four people left with fewer than
  four good photos. 36 of 166 were removed this way.
- Limits, stated plainly: it is small (336 same-person pairs, 8,049 different-person pairs: at a false-match rate of 1e-3 the threshold rests on the
  8 highest-scoring impostor pairs), it is public figures, mostly adults in portraits, from 1860 to now, many in black and white, and **it says
  nothing about demographic fairness**. Children, profiles, masks and poor light in family photos will do worse. Same-event pairs are easier than
  the age gaps the set also has.
- The small-face test is *synthetic*: each portrait's face region is cut out, shrunk so the face's shorter side is 12 to 96 px, and pasted onto a
  1440 x 1080 canvas of smooth random colour with noise (six per canvas, random places). Ground truth is the box the same detector found on the
  full-size portrait, so it measures how much shrinking costs, not how good the detector is on real crowds.

Run it: `scripts/fetch-face-eval-set.sh models/face-eval`, `scripts/fetch-models.sh` and
`LOCK=models/faces-bakeoff.lock scripts/fetch-models.sh models/faces`, then
`FACES_MODEL_DIR=models/faces FACES_EVAL_DIR=models/face-eval cargo test --release -p cyanotype-faces --test bakeoff -- --ignored --nocapture`.
The opt-in recognizers are measured too when their files are in `FACES_MODEL_DIR` as `arcface_mbf_w600k.onnx` and `arcface_r50_w600k.onnx` (nothing fetches them, in CI or here: put them there from the InsightFace v0.7 release
zips or the Hugging Face files the worker downloads; they are the same bytes, see below). Time and memory: `cargo run --release -p cyanotype-faces --example bench` (its header says how; `--arcface FILE` runs an ArcFace network).

### Verification accuracy

Largest face of each photo, detected by YuNet and aligned by our code, fingerprinted by each recognizer. TAR is the true-accept rate at a fixed
false-match rate (FMR); the threshold is read off the impostor pairs.

| Recognizer | Size | TAR @ FMR 1e-2 | **TAR @ FMR 1e-3** | threshold for 1e-3 | AUC | time per face (1 face, 2 threads) |
| --- | --- | --- | --- | --- | --- | --- |
| **SFace (float)** | 37 MB | 99.1 % | **95.8 %** | cosine 0.349 | 0.9996 | 25 ms |
| SFace (8-bit) | 10 MB | 98.8 % | 94.0 % | cosine 0.367 | 0.9995 | 90 ms |

**With the opt-in ArcFace recognizers** (the same photos, detector and alignment, measured by `tests/bakeoff.rs` in Rust on the shared dev box, release build, 2 threads, 130 photos of 22 people, 336 genuine and 8,049 impostor pairs;
the SFace row is this run's, it reproduces the one above). TAR at FMR 1e-3 with each condition's own threshold. "Face 32 px" and "24 px": every photo is scaled down until the face's shorter side is that many pixels, the face is found again by
YuNet on the small picture, aligned and fingerprinted:

| Recognizer | TAR @ 1e-2 | threshold for 1e-3 | AUC | **as found** | **face 32 px** | **face 24 px** | time per face |
| --- | --- | --- | --- | --- | --- | --- | --- |
| SFace | 99.1 % | cosine 0.349 | 0.9996 | 95.8 % | 92.7 % | 77.9 % | 23 ms |
| ArcFace MobileFaceNet (`w600k_mbf`) | 100 % | cosine 0.212 | 1.0000 | 99.1 % | 96.7 % | 90.3 % | 16 ms |
| ArcFace ResNet-50 (`w600k_r50`) | 100 % | cosine 0.193 | 1.0000 | 100 % | 100 % | 99.1 % | 104 ms (contended) |

A cross-check in Python on the same set (not part of the repository) read 95.2 / 99.4 / 100 % as found and, for 32 and 24 px, SFace 95.5 / 88.1, MobileFaceNet 98.8 / 96.7, ResNet-50 100 / 100 %. The two agree on the order and, as found, within
a point (95.2 % is also what this run reads for SFace at the published 0.363 threshold, see above; the Python run's threshold rule was not compared). **They disagree on small faces:** the Rust figures for 32 and 24 px are lower (SFace 92.7 / 77.9 against 95.5 / 88.1), most
probably because of how the face is shrunk (here the whole photo is scaled and YuNet finds the face and its landmarks again on the small picture, so a worse detection adds to the recognizer's own loss), which we did not reproduce the Python side of. The size of the advantage of ArcFace
over SFace for small faces is therefore a range, not a number; the direction is not in doubt.

**The weights are the same.** The files of Immich's Hugging Face mirror, at the commits the worker downloads, are byte for byte the InsightFace v0.7 release zips' (`buffalo_s.zip`'s `w600k_mbf.onnx` and `buffalo_l.zip`'s `w600k_r50.onnx`) that were measured:
`9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f` (13,616,099 bytes) and `4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43` (174,383,860 bytes), compared on 2026-12-06.

At OpenCV's published cosine threshold of 0.363 the float model has a TAR of 95.2 % and an FMR of 0.05 % on this set, so the published threshold
carries over. (The same crops fed as BGR instead of RGB give 94.3 %: the channel order matters little to this model; RGB is what OpenCV's own
wrapper does.) The 8-bit model is smaller on disk and slower here (the integer kernels did not pay off on this CPU) and less accurate: float wins on
both counts. On the first, uncleaned version of the set (labels as Commons had them) the same measure read 79.9 % TAR, which is what wrong labels do;
the cleaning is described above.

### Small faces and detector input size

Recall of faces of a given size (shorter side of the box, in pixels) on 1440 x 1080 canvases, by the size the detector's input is scaled to
(long edge; a bigger input costs more time and finds smaller faces):

| face px | 640 | 960 | **1280** | 1440 | 1920 (enlarged) |
| --- | --- | --- | --- | --- | --- |
| 16 | 0 % | 25 % | 64 % | 75 % | 94 % |
| 20 | 6 % | 55 % | 82 % | 94 % | 99 % |
| 24 | 27 % | 73 % | 94 % | 97 % | 99 % |
| **32** | 66 % | 94 % | **98.5 %** | 100 % | 100 % |
| 40 | 85 % | 98 % | 99 % | 100 % | 100 % |
| 48 and up | 94-100 % | 100 % | 100 % | 100 % | 100 % |
| false detections per canvas | 0.01 | 0.01 | 0.02 | 0.04 | 0.06 |
| detector time per canvas (2 threads) | 17 ms | 38 ms | 90 ms | 101 ms | 184 ms |

And how good is the fingerprint of a small face? Share of found faces whose fingerprint is within the 1e-3 threshold (cosine 0.349) of the same
person's fingerprint from the full-size photo: 16 px 88 % (mean cosine 0.48), 20 px 93 % (0.62), 24 px 97 % (0.71), **32 px 98 % (0.82)**, 40 px and up 100 %.
So 32 px is where a fingerprint becomes dependable, and that is the size the settings ask for.

### What was chosen, and the judgement

- **YuNet 2026-05 at 1280 px, SFace float.** 1280 finds 98.5 % of 32 px faces for under 100 ms (one thread); 960 loses 5 % of them for half the time,
  1440 gains 1.5 % for a little more.
- **Is it good enough to switch on? Yes, as an opt-in, with the default off.** On this (hard, age-spanning) set the models separate people almost
  perfectly (AUC 0.9996; 95.8 % of the same-person pairs accepted while 0.1 % of different-person pairs are), the detector finds 98 % of faces at 32 px and up
  with 0.02 false detections per photo, and the whole job fits the memory the worker has (below). That is good enough to *propose* groups of faces for a person
  to review, which is what the next step does. It is **not** good enough to name people unattended, to guarantee that a group holds one person only, or to
  claim it works equally well for everyone: the set is small, one-sided, and cannot show demographic differences. The sweep and the delete command make it
  safe to try and to undo.

## Settings

| Setting | Where | Default | |
| --- | --- | --- | --- |
| `FACES_ENABLED` | worker, assets | `0` | `1`, `true`, `yes`, `on` switch it on. Must be the same for both services. |
| `WORKER_FACES_THREADS` | worker | `1` | Intra-op threads of the two sessions (1 leaves a core of a 2 vCPU host to thumbnails and Postgres; 2 takes about 30 % off the time). |
| `FACES_MODEL_DIR` | worker | `<SEARCH_MODEL_DIR>/faces`, i.e. `/opt/cyanotype/models/faces` | Where `yunet.onnx` and `sface.onnx` are. |
| `FACES_RECOGNIZER` | worker, assets | `sface` | `sface`, `arcface-mbf` or `arcface-r50` (any case). Read once at start by both services, which must agree; unknown values stop them at start. The two ArcFace ones are opt-in, see "Better recognizers, opt in". |
| `FACES_ACCEPT_INSIGHTFACE_LICENSE` | worker, assets | `0` | `1`, `true`, `yes`, `on`: you accept that InsightFace's weights are for non-commercial research only. Required by `arcface-mbf` and `arcface-r50` (both services refuse to start without it), ignored by `sface`. |
| `FACES_SMALL_FACES` | worker, assets | `0` | `1`, `true`, `yes`, `on` or `0`, `false`, `no`, `off` (any case; unset or empty is off, anything else stops both services at start). After the normal jobs, read each original once more and look for faces too small for the preview: "Small faces, opt in". |
| `FACES_DOWNLOAD_DIR` | worker | `/var/lib/cyanotype/models/faces` | Where an opt-in recognizer's weights are downloaded and kept (a persistent, writable directory: the `faces_models` volume in the compose files). Unused by `sface`. |

Fixed in code (`apps/worker/src/faces.rs`, `crates/cyanotype-faces`): detector input 1280 px on the long edge (previews are smaller and are not
enlarged), score threshold 0.7, overlap threshold 0.3, at most 64 faces per photo, 32 px minimum for a fingerprint, unload after 300 s idle,
sweep every 900 s. The small-face pass (`apps/worker/src/faces_small.rs`, `crates/cyanotype-faces/src/tiles.rs`): working picture at most 4096 px and 12.6 MP and at least 2160 px, decode estimate at most 128 MB,
tiles of 960 px with 192 px overlap, 32 px minimum in the working picture, 0.8 minimum score for a face the preview pass did not find.

An unload also trims the allocator so the memory goes back to the OS (`apps/worker/src/memory.rs`, see docs/pets.md).

**Changing the model.** `crates/cyanotype-core/src/faces.rs` has `VERSION` and the model descriptors (`faces::Model`: the id stored in `faces.model`, the dimension, the name of the
HNSW index, the weights' file name, how the crop is fed to the network and the people thresholds); `models/faces.lock` pins SFace's files and `apps/worker/src/face_download.rs` the downloaded ones. A new model gets a new descriptor with a
new id (and its own HNSW index in a migration, like `0029_faces.sql` and `0039_faces_arcface.sql` do: the index is partial on `model`, and every people query builds its `halfvec(N)` cast and its `model = ...` predicate from the
descriptor so that the planner uses that index), a change of how faces are made a higher `VERSION`; the `faces` job's version is `VERSION`, so a new one must be higher than every version before it. Either scans the library again at low
priority; the previous rows stay until every photo has the new ones, then the worker removes them.

## Cost: time and memory

Measured on a 4-core development machine (shared with other work), release build, one thread, previews of 1440 px, a mix of 20 portraits and 30
photos without faces (so the faces per photo are about 0.7):

| | |
| --- | --- |
| detection, one photo, detector input 1280 | 75 ms (960: 32 ms; 1440: 87 ms) |
| alignment and fingerprint, per face | 27-33 ms |
| whole job per photo (median / p95), without the download and the store | 105 ms / 140 ms at 1280 (63 / 79 ms at 960); with 2 threads 74 / 150 ms |
| loading the two models | about 100 ms |

**Resident memory** (`/proc/self/status`, steady state after processing photos):

| | resident |
| --- | --- |
| SigLIP 2 image tower loaded and used (the search job) | 140 MB |
| + face models loaded | 174 MB (+34 MB) |
| + after scanning photos (activations, allocator slack) | 213 MB (+73 MB over the image tower alone) |

*Answer to "does it fit the 1280m worker next to the SigLIP image tower?"* Yes. The compose file's 1280m is the 640 MB decode budget plus the models
that stay resident plus runtime slack; the face models add about 75 MB when all three loops have their models loaded (search 140, text about 100 per
`docs/build.md`, faces 75: about 315 MB), inside the slack that was left, and a face job's transient memory (the decoded preview, the 1280 px input
tensor of about 15 MB, the activations) is paid for out of the shared budget (96 MB per job). The limit is unchanged; `worker.rss_bytes` and
`faces.model_loaded` show it live.

**With the opt-in recognizers** (`cargo run --release -p cyanotype-faces --example bench -- --threads 1 --rounds 2 [--arcface FILE] <the 130 evaluation photos>`, measured on the shared 4-core dev box, release build, one thread, each photo
scaled to 1440 px; resident memory is `VmRSS`; the SigLIP 2 tower was not loaded in this run, so these are the face models alone and the rows above stand for it):

| | SFace | ArcFace MobileFaceNet | ArcFace ResNet-50 |
| --- | --- | --- | --- |
| load time | 197 ms | 112 ms | 955 ms |
| resident after loading | 66 MB | 50 MB | **285 MB** |
| resident after scanning the 130 photos twice | 113 MB | 105 MB | **311 MB** |
| process peak (includes the benchmark's decode of the full-size originals) | 283 MB | 261 MB | 469 MB |
| alignment and fingerprint per face (busiest photo, 8 faces) | 36 ms | 16 ms | 180 ms |
| median / p95 per photo, with the decode of the original, second round | 121 / 213 ms | 104 / 215 ms | 243 / 490 ms |

*Does it fit the 1280m worker?* SFace and MobileFaceNet: yes, as above (MobileFaceNet is a little smaller). **ArcFace ResNet-50 holds about 200 MB more** than SFace (311 against 113 MB once it has scanned), which is most of the slack the 1280m limit
had left (640 MB budget + the search models + the face models + libheif and allocator slack). The models are outside the byte budget, so for that model a faces job holds `R50_TRANSIENT_BYTES` of it (the usual 96 MB plus the
200 MB: while it scans, other jobs get less of the budget) and the model is dropped after **one** idle minute instead of five (`apps/worker/src/faces.rs`). That keeps the worst case inside the limit as far as we could measure but leaves little room: **on a host with memory
to spare, raise the worker's memory limit to 1536m when you choose `arcface-r50`** (`WORKER_MEM_LIMIT=1536m` in `.env.prod`; the default stays 1280m). Not measured: the whole worker at its limit with ResNet-50, the search models and an upload burst together.

*Backfill of 50,000 photos.* About 105 ms of model time per photo here, plus the preview's decode, its download and the database write (about 40 ms):
roughly 0.15 s a photo. A shared 2 vCPU VPS with one thread is slower than this machine, by 1.5 to 2 times, and a family library has more faces per photo
than this mix: **plan on 3 to 5 hours** for 50,000 photos at the default one thread (2 to 3 hours with two), in the background behind uploads, search
indexing and text. The queue is a job per photo; `GET /assets/processing` shows `faces.percent`.

## Operating it

- Turn on: set `FACES_ENABLED=1` in `.env.prod`, redeploy (`docs/deploy.md`). Nothing to install: the models are in the worker image. (Opt-in recognizers: "Better recognizers, opt in".)
- Watch: `GET /assets/processing` (`faces`: `scanned`, `total`, `found`, `queued`, `running`, `failed`, `percent`), the Datadog dashboard
  (backlog, photos per minute, time per photo, faces per photo), and the metrics below. Failed `faces` jobs show in the failure list and "Retry
  failed" requeues them.
- Turn off: unset it and restart. Existing data stays until you delete it. (The small-face pass is its own switch, `FACES_SMALL_FACES`; off, nothing new is read and what it found stays, "Small faces, opt in".)
- Delete: `cyanotype faces delete --apply` (above).

The active recognizer is reported in three places: the worker's start-up log line `face recognizer` (`model`, `recognizer`), the `faces` entry of `GET /assets/processing` (`model`, the id stored with the faces, and `recognizer`, the
`FACES_RECOGNIZER` value) and the `model` tag of the metrics below.

Metrics (`docs/observability.md`): the small-face pass has its own, `cyanotype.faces.small.duration`, `.tiles`, `.per_photo`, `.skipped` (tag `reason`) and `.failed`, and logs one `small faces searched` line a photo (path, tiles, detections, faces added and given a fingerprint); `cyanotype.faces.model_loaded` (gauge, tag `model`), `cyanotype.faces.duration` (ms per photo, tag `model`),
`cyanotype.faces.per_photo` (faces found per photo), `cyanotype.faces.model_load_ms`, `cyanotype.faces.model_unavailable` (an opt-in model could not be downloaded or verified), the `faces` kind of `queue.*` and `jobs.*`.

## Tests

- `crates/cyanotype-faces`: unit tests with no model for the YuNet decoding (cell, box and landmark formulas), non-maximum suppression, the input plan and
  tensor, the similarity transform (a known rotation, scale and shift is recovered; the template maps to itself; degenerate input) and the 112 x 112 warp
  (landmarks land on the template); `tests/model.rs` with the real models on three public-domain portraits (a face is found where it is, landmark order,
  same person closer than another, no face in a gradient, small faces get no fingerprint); `tests/bakeoff.rs` (ignored) is the measurement above.
- `crates/cyanotype-core/tests/faces.rs` (needs `DATABASE_URL`): rows replaced, never duplicated; halfvec stored and searchable through the index, wrong
  dimension refused; nothing stored for a photo being deleted; the sweep; progress; the cascade on photo and account deletion; `delete_all` (dry run, one
  owner, everyone); forgetting after an edit; pruning replaced models.
- `apps/worker/src/faces.rs`: the job against a real database, bucket and models: a portrait gets a face with a fingerprint and running again replaces
  it; skips and failure classes; the sweep and the pruning.
- `apps/assets`: the processing report (absent while off, owner-scoped on) and the purge removing a photo's faces, rejections and orphaned unnamed people;
  `routes/people_tests.rs`: the switch (every People route a `404` while off), the list with counts and covers, owner isolation on every verb, rename/hide/cover
  with bad input, merge and delete, the bulk changes (hide, show, delete, merge with the name rules; all or nothing; another owner's id is a `404`), the cover choices (paged, hidden photos,
  owner), the pending count (right, one query's worth for every person, never from another owner's faces, moves with a Yes and a No), "not this person", assign and reject, suggestions, the Hidden view, a photo's faces, and that no share link carries anything of it.
- Recognizers: `cyanotype_core::faces` (unit: the settings are read strictly, an unknown value and a missing licence acceptance are errors that name the variable, ids and indexes are distinct, every model has its migration index), `people_math` (unit:
  every threshold set keeps the orderings), `cyanotype-faces` `sface.rs` (unit: SFace's input is byte for byte what it was, ArcFace's is `(x - 127.5) / 127.5`), `apps/worker/src/face_download.rs` (unit, against a local HTTP server: a
  verified download is installed and reused, a wrong, short, long or failed one is never installed and leaves nothing behind, an unwritable directory is an error naming `FACES_DOWNLOAD_DIR`), and a model switch with the real networks in
  `apps/worker/src/faces.rs` (runs when `FACES_TEST_WEIGHTS_DIR` has `arcface_mbf_w600k.onnx`; CI has none and skips it).
- Small faces: `crates/cyanotype-faces/src/tiles.rs` (unit, no model: the tiles cover the picture with the overlap and never exceed the tile, a face up to the overlap is whole in some tile, boxes cut by an inner edge are dropped, the merge adds,
  upgrades and leaves alone as described, a partial box inside a known face is no new face, the cap holds); `apps/worker/src/faces_small.rs` (unit: the choice of reduction per format, plans for JPEG, progressive JPEG, HEIC grids and
  too-small files, the working picture is upright like the preview for EXIF orientation 6, the reservation formula and its bound, and the end-to-end job against a real database, bucket and models: a face of 26 px in the preview that the preview pass
  finds but cannot fingerprint gets its fingerprint **in the same row, keeping its person**, at the box where it was pasted; a normal rescan clears and redoes the pass; an edited photo is recorded as skipped);
  `crates/cyanotype-core/tests/faces.rs` (the store: add, upgrade, no write if the scan or recipe moved on, progress, a rescan clears the pass and keeps a decided small face without its fingerprint, a rotate or crop does not); `apps/worker/src/memcal.rs` `small_faces_decode_stays_inside_what_the_job_reserves`
  (decode peaks of JPEG 12/24/48 MP, progressive, PNG and HEIC grids, measured in a process of their own, stay inside what the job reserves; no model needed); the settings parsing in `cyanotype_core::faces`; the health card in
  `apps/assets/src/routes/health_tests.rs` and `FacesCard.test.tsx`. The measurements: `tests/bakeoff.rs small_faces`, `examples/bench.rs --small-edge`, `faces_small::tests::measure`.
- `crates/cyanotype-core/tests/people.rs`: **switching the recognizer** (SFace to MobileFaceNet and back, half way to ResNet-50 and back to SFace: after every rescanned photo the owner's view, people, names, counts, who decided, rejections, not-a-face marks
  and covers, is identical; and the grouping run in the middle changes nothing); a rescan after a rotate, a version change and a model change keeps people, rejections and covers; grouping makes people only
  from enough faces; a new face joins the right person and never one it was rejected from; the owner's decisions win and other owners are invisible; faces of one
  photo are never one person; one person never gets two faces of a photo from a run (a join, a group joining, two faces or two groups competing for the same person, for every
  recognizer), doubles are repaired (automatic with automatic keeps the closer, the owner's face stays over an automatic one, the owner's own pair is left alone, no rejection)
  and suggestions and pending counts skip such photos; the queue (quiet period, queued scans, newer requests); suggestions; cascades; `delete_all`; the HNSW index is used (also by the suggestion and pending statements, with the photo check an index lookup). `people_math`
  has the unit tests of the arithmetic. Web: `peopleText.test.ts`, `People.test.tsx`, `PersonPage.test.tsx`, `FaceChips.test.tsx` and `e2e/people-layout.spec.ts`
  (phone widths 320 to 414, desktop, dark).
- People in search, albums and bulk actions: `query_parse.rs` (unit: the name rules above), `routes/people_tests.rs` (the person's timeline and its paging, the `person`
  scope on every bulk verb and its owner isolation, "Save as album" from a person and from a filtered subset, the shared album that leaks nothing, the filter
  alone and together, with dates, favorites, the trash and hidden photos, another owner's id, malformed and too many, names in a query and their chips, smart
  albums with a people rule, and with the switch off: the parameter ignored, the scopes and rule refused, the parser silent, a saved rule matching nothing),
  `manifest.rs` (a people rule stays out). Web: `peopleText.test.ts`, `searchText.test.ts`, `smartText.test.ts`, `PeoplePicker.test.tsx`, `FilterSheet.test.tsx`,
  `SmartAlbumEditor.test.tsx`, `Search.test.tsx`, `PersonPage.test.tsx` (the timeline, live refresh, select all through the scope) and
  `e2e/people-search-layout.spec.ts`.
- Not a face and faces on the photo: `crates/cyanotype-core/tests/people.rs` (a marked detection is never grouped, joined or suggested and is left out of the run's
  numbers; the mark survives a rotate, an edit and a rescan, also by box; undo; another owner's faces), `routes/people_tests.rs` (marking and undoing over the API: the
  person's counts and photos, the cover, an unnamed person's removal, suggestions, `dismissed` in a photo's faces, `404` for someone else's face and while off, assigning
  a marked face). Web: `FaceChips.test.tsx` (both dialogs with the box, Not a face, the regions, the Info row), `PersonPage.test.tsx` ("Is this X?" dialog, Not a face and its
  undo), `e2e/viewer-faces-layout.spec.ts` (regions on the faces at fit, zoom and pan with the mouse and CDP touch, hover, focus and keyboard, a click opening a face but a
  double tap, pinch or pan never doing so, hidden and marked faces absent, the dialog at 320, 375, 414 and 1280 px light and dark) and `e2e/people-layout.spec.ts`.
