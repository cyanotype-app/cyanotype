//! The small-face pass of the faces loop (`FACES_SMALL_FACES=1`, docs/faces.md, "Small faces, opt in"): the preview is at most 1440 px, so a face has to
//! be about 2.2 % of the photo's long edge to be fingerprinted there. This pass decodes the *original* once more, at the largest reduction that keeps its
//! memory known (a *working picture* of at most [`MAX_WORK_EDGE`] px on the long edge and [`MAX_WORK_PIXELS`] pixels), searches it for faces in
//! overlapping tiles (`cyanotype_faces::tiles`: the detector never sees more than one tile) and fingerprints each face from an aligned crop of the working
//! picture. What it finds is merged with what the preview pass stored: stored faces are never replaced, a stored face without a fingerprint gets one,
//! and faces nobody found are added (all with `faces.small = true`).
//!
//! It is not a queued job: the photos still to do are the scans without a `small_version`, found by [`store::next_small_candidate`], which makes the loop's
//! backfill, a switch of the setting and a lost result the same query. The loop runs it only when no `faces` job can be claimed, under the permit it shares with
//! the other models, so it is the least urgent work there is.
//!
//! Memory. Nothing here decodes a whole large original. Per format ([`plan`]): JPEG through the IDCT's 1/2, 1/4 or 1/8 scaling (a plain decode only when the
//! photo has at most [`MAX_WORK_PIXELS`]), PNG row by row, HEIC and AVIF grids tile by tile, the embedded JPEG of a RAW like a JPEG (the sensor data is never
//! developed), anything else only when its own decode fits [`MAX_DECODE_BYTES`]; a photo for which no decode fits is recorded as skipped, with the reason.
//! The job reserves its bound from the worker's byte budget (`WORKER_MEMORY_BUDGET_MB`) before it decodes and waits for it like any heavy job:
//! [`reserve_bytes`].
use std::sync::Arc;

use anyhow::{Context, Result};
use cyanotype_core::{
    faces::{self as store, KnownFace, NewFace, SmallFound},
    metrics,
};
use cyanotype_faces::{
    Engine, Face,
    tiles::{self, Known, TileConfig},
};
use image::DynamicImage;

use crate::{
    formats::{self, Kind},
    handlers::Ctx,
    imaging, media, raw,
};

/// The working picture's longest edge: 12.6 MP at 4:3, 38 MB of RGB.
pub const MAX_WORK_EDGE: u32 = 4096;
pub const MAX_WORK_PIXELS: u64 = 4096 * 3072;
/// Below this long edge the picture has too few pixels more than the preview (1440 px) to be worth a search: faces that are 32 px in it are still
/// 1 / 45 of the width, and a preview face needs 1 / 45 already.
pub const MIN_WORK_EDGE: u32 = 2160;
/// The most the decode of the original may be estimated to need (`media::Prepared::cost_bytes`, the estimates of docs/build.md). A file whose cheapest
/// decode over [`MIN_WORK_EDGE`] costs more is skipped.
pub const MAX_DECODE_BYTES: u64 = 128 << 20;
/// What every job allows for beyond what is counted (S3 and database buffers, the models' scratch, allocator slack), as the thumbnail job does.
const JOB_OVERHEAD_BYTES: u64 = 48 << 20;
/// Reading a RAW's headers may hold a decompressed copy of the sensor samples (the thumbnail job's figure, `handlers::RAW_INSPECT_FACTOR`).
const RAW_INSPECT_FACTOR: u64 = 3;

pub fn tile_config() -> TileConfig {
    TileConfig::default()
}

/// How the working picture is made.
enum Source {
    /// A file `media` decodes (JPEG, PNG, WebP, HEIC, AVIF): reduced and upright.
    File(Box<media::Prepared>),
    /// The embedded JPEG of a RAW, from byte `offset` of the file, with the EXIF orientation to apply.
    RawPreview {
        offset: usize,
        orientation: u8,
        edge: u32,
        reduced: bool,
    },
}

/// What the pass will do with a file: the decode, the size of the working picture it makes and what it needs.
pub struct Plan {
    source: Source,
    /// The working picture's size.
    pub dims: (u32, u32),
    /// The estimated peak of the decode alone.
    pub decode_bytes: u64,
    /// Which decoder runs (the `jobs.decode_path` names, `raw_preview` for a RAW).
    pub path: &'static str,
}

pub enum Planned {
    Go(Plan),
    /// Not worth searching, or no decode that fits: the note to record.
    Skip(&'static str),
}

fn limits() -> media::Limits {
    media::Limits {
        max_decode_bytes: MAX_DECODE_BYTES,
        allow_raw_develop: false,
    }
}

/// Target long edges worth trying for a picture whose long edge is `long`, largest first: what the reduced decoders can give. A JPEG's IDCT
/// scales by 1/1, 1/2, 1/4, 1/8; the streamed PNG and HEIC decoders average whole numbers of pixels.
fn edges(long: u32, jpeg_scaling: bool) -> Vec<u32> {
    let mut v: Vec<u32> = if jpeg_scaling {
        [8u32, 4, 2, 1].iter().map(|n| (long * n).div_ceil(8)).collect()
    } else {
        (1..=8u32).map(|k| long.div_ceil(k)).collect()
    };
    v.dedup();
    v
}

/// The largest working picture that fits the bounds, if any, from the dimensions and the file's reduced decoders. `try_edge` says what the decode of an
/// edge would cost and use, `None` when it cannot be done within [`MAX_DECODE_BYTES`].
fn choose<T>(
    w: u32,
    h: u32,
    jpeg_scaling: bool,
    mut try_edge: impl FnMut(u32) -> Option<T>,
) -> Option<(u32, (u32, u32), T)> {
    let long = w.max(h);
    for e in edges(long, jpeg_scaling) {
        if e < MIN_WORK_EDGE {
            break;
        }
        let dims = imaging::fit_within(w, h, e);
        if e > MAX_WORK_EDGE || u64::from(dims.0) * u64::from(dims.1) > MAX_WORK_PIXELS {
            continue;
        }
        if let Some(t) = try_edge(e) {
            return Some((e, dims, t));
        }
    }
    None
}

/// Read the headers of `bytes` and decide how to make the working picture, without decoding any pixels.
pub fn plan(kind: Kind, bytes: &Arc<Vec<u8>>) -> Result<Planned> {
    if kind == Kind::Raw {
        return plan_raw(bytes);
    }
    let first = media::prepare_for(kind, bytes, limits(), imaging::PREVIEW_EDGE)?;
    let (w, h) = (first.width, first.height);
    if w.max(h) < MIN_WORK_EDGE {
        return Ok(Planned::Skip(store::NOTE_NOT_LARGER));
    }
    let jpeg_scaling =
        kind == Kind::Jpeg && imaging::jpeg_info(bytes).is_some_and(|i| i.scalable() && (i.width, i.height) != (0, 0));
    // A decode that needs the whole picture (`full`, `heif`: no reduced decoder applies) is only for a picture that already is the working picture: a
    // reduction after it would put the full-size buffer in memory, which is what this pass never does.
    let whole_is_working = u64::from(w) * u64::from(h) <= MAX_WORK_PIXELS;
    let found = choose(w, h, jpeg_scaling, |edge| {
        let p = media::prepare_for(kind, bytes, limits(), edge).ok()?;
        (p.refusal.is_none() && (whole_is_working || !matches!(p.path(), "full" | "heif"))).then_some(p)
    });
    Ok(match found {
        Some((_, dims, p)) => Planned::Go(Plan {
            dims,
            decode_bytes: p.cost_bytes,
            path: p.path(),
            source: Source::File(Box::new(p)),
        }),
        None => Planned::Skip(store::NOTE_NO_CHEAP_DECODE),
    })
}

/// A RAW: the largest embedded JPEG, which is also what the preview was made from. Never developed.
fn plan_raw(bytes: &Arc<Vec<u8>>) -> Result<Planned> {
    // `raw` picks the embedded JPEG by what a *plain* decode would cost; this pass decodes it reduced (its own costing below), so that limit is lifted.
    let header = raw::inspect(
        bytes,
        raw::Limits {
            max_decode_bytes: 1 << 30,
            allow_develop: false,
        },
    )?;
    let Ok(raw::Plan::Preview(c)) = &header.plan else {
        return Ok(Planned::Skip(store::NOTE_NO_CHEAP_DECODE));
    };
    if c.width.max(c.height) < MIN_WORK_EDGE {
        return Ok(Planned::Skip(store::NOTE_NOT_LARGER));
    }
    let slice = &bytes[c.offset..];
    let info = imaging::jpeg_info(slice).filter(|i| i.scalable());
    let orientation = raw::preview_orientation(header.exif.orientation, header.sensor, (c.width, c.height));
    let found = choose(c.width, c.height, info.is_some(), |edge| match &info {
        Some(i) => {
            let cost = i.scaled_cost_bytes_for(edge);
            (cost <= MAX_DECODE_BYTES).then_some((cost, i.scale_eighths_for(edge) < 8))
        }
        None => {
            let cost = c.pixels() * raw::PREVIEW_BYTES_PER_PIXEL;
            (cost <= MAX_DECODE_BYTES && edge == c.width.max(c.height)).then_some((cost, false))
        }
    });
    Ok(match found {
        Some((edge, dims, (cost, reduced))) => Planned::Go(Plan {
            dims: if (5..=8).contains(&orientation) {
                (dims.1, dims.0)
            } else {
                dims
            },
            decode_bytes: cost,
            path: "raw_preview",
            source: Source::RawPreview {
                offset: c.offset,
                orientation,
                edge,
                reduced,
            },
        }),
        None => Planned::Skip(store::NOTE_NO_CHEAP_DECODE),
    })
}

/// What the job reserves from the worker's byte budget, `size` being the original's: the original in memory while it is decoded, the decoder's own
/// peak, the upright copy of the working picture, then (the original is dropped by then) the working picture, one tile's copy, the detector's input and
/// activations ([`tiles::tile_bytes`]: 75 MB for 960 x 960) and `models` (the recognizer's resident memory beyond SFace's: 200 MB for ResNet-50), plus the usual
/// allowance. The larger of the two phases, because they do not overlap.
pub fn reserve_bytes(size: u64, p: &Plan, tile: u32, models: u64) -> u64 {
    let work = u64::from(p.dims.0) * u64::from(p.dims.1) * 3;
    let decode = size + p.decode_bytes + work;
    let search = work + tiles::tile_bytes(tile) + models;
    JOB_OVERHEAD_BYTES + decode.max(search)
}

/// An RGB8 picture.
pub struct Working {
    pub rgb: Vec<u8>,
    pub w: u32,
    pub h: u32,
}

fn into_working(img: DynamicImage) -> Working {
    let (w, h) = (img.width(), img.height());
    let rgb = if img.color().has_alpha() {
        // Over white, like the preview pass reads it.
        let rgba = img.into_rgba8();
        rgba.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let a = u32::from(p[3]);
                [0, 1, 2].map(|c| ((u32::from(p[c]) * a + 255 * (255 - a)) / 255) as u8)
            })
            .collect()
    } else {
        img.into_rgb8().into_raw()
    };
    Working { rgb, w, h }
}

/// Decode the working picture, upright, as `plan` said.
pub fn decode(p: &Plan, bytes: &Arc<Vec<u8>>) -> Result<Working> {
    let img = match &p.source {
        Source::File(prepared) => media::decode_upright(prepared, bytes)?,
        Source::RawPreview {
            offset,
            orientation,
            edge,
            reduced,
        } => {
            let slice = &bytes[*offset..];
            let img = if *reduced {
                imaging::decode_jpeg_scaled_to(slice, *edge)?
            } else {
                image::ImageReader::with_format(std::io::Cursor::new(slice), image::ImageFormat::Jpeg)
                    .decode()
                    .context("decode embedded JPEG")?
            };
            imaging::apply_orientation(img, *orientation)
        }
    };
    Ok(into_working(img))
}

/// The stored shape of a found face (fractions of the picture, which are the preview's too: the same picture at another size).
fn to_new(f: &Face, w: u32, h: u32) -> NewFace {
    crate::faces::to_new_faces(std::slice::from_ref(f), w, h).remove(0)
}

/// What the search of one working picture found, with its numbers for the log and the metrics.
#[derive(Debug, Default)]
pub struct Searched {
    pub found: SmallFound,
    pub tiles: usize,
    pub detections: usize,
}

/// Search `work` in tiles and merge with the faces `known` (the scan's). The recognizer runs only for faces that are new or get their first fingerprint.
pub fn search(engine: &Engine, work: &Working, known: &[KnownFace], cfg: &TileConfig) -> Result<Searched> {
    let dets = tiles::detect_tiled(engine.detector(), &work.rgb, work.w, work.h, cfg)?;
    let boxes: Vec<Known> = known
        .iter()
        .map(|k| Known {
            bbox: k.bbox,
            fingerprinted: k.fingerprinted,
        })
        .collect();
    let merge = tiles::plan_merge(&boxes, &dets, work.w, work.h, cfg);
    let mut out = Searched {
        tiles: tiles::grid(work.w, work.h, cfg).len(),
        detections: dets.len(),
        ..Searched::default()
    };
    // A face that cannot be aligned has no fingerprint and is not kept: this pass adds only faces it can fingerprint.
    for (i, d) in &merge.upgrades {
        if let Some(embedding) = engine.embed_face(&work.rgb, work.w, work.h, d)? {
            let f = to_new(
                &Face {
                    detection: *d,
                    embedding: Some(embedding),
                },
                work.w,
                work.h,
            );
            out.found.upgrades.push((known[*i].id, f));
        }
    }
    for d in &merge.added {
        if let Some(embedding) = engine.embed_face(&work.rgb, work.w, work.h, d)? {
            out.found.added.push(to_new(
                &Face {
                    detection: *d,
                    embedding: Some(embedding),
                },
                work.w,
                work.h,
            ));
        }
    }
    Ok(out)
}

/// Short, stable names of the notes, for metric tags.
pub fn reason_tag(note: &str) -> &'static str {
    match note {
        store::NOTE_EDITED => "edited",
        store::NOTE_NOT_LARGER => "not_larger",
        store::NOTE_NO_CHEAP_DECODE => "no_cheap_decode",
        _ => "undecodable",
    }
}

/// How one photo went.
pub enum Done {
    /// Looked at it (faces added or upgraded: the count).
    Searched(usize),
    /// Recorded without looking, with the note.
    Skipped(&'static str),
    /// A rescan or an edit moved the photo on while it was searched; nothing recorded, it is visited again.
    Moved,
}

async fn record(
    ctx: &Ctx,
    finder: &crate::faces::Finder,
    c: &store::SmallCandidate,
    note: &'static str,
) -> Result<Done> {
    let m = finder.model;
    store::store_small(
        &ctx.db,
        c.asset_id,
        m.name,
        store::VERSION,
        store::SMALL_VERSION,
        &SmallFound::default(),
        Some(note),
    )
    .await
    .context("record skipped small-face pass")?;
    metrics::global().count(
        "faces.small.skipped",
        1,
        &[("model", m.name), ("reason", reason_tag(note))],
    );
    Ok(Done::Skipped(note))
}

/// Do the small-face pass for one photo. Errors are for the caller (storage or database trouble, to be tried again later); a file that cannot be
/// decoded or has no decode that fits is recorded as skipped, so it is not read again.
pub async fn run_one(ctx: &Arc<Ctx>, finder: &Arc<crate::faces::Finder>, c: &store::SmallCandidate) -> Result<Done> {
    let started = std::time::Instant::now();
    let m = finder.model;
    if c.edited {
        // The preview is of the edited picture (rotated, straightened, cropped); faces found on the original would have to be carried through the same
        // steps, and the decode for it is the recipe's own. Not done: the faces of an edited photo are the preview's.
        return record(ctx, finder, c, store::NOTE_EDITED).await;
    }
    if let (Some(w), Some(h)) = (c.width, c.height)
        && (w.max(h) as u32) < MIN_WORK_EDGE
    {
        return record(ctx, finder, c, store::NOTE_NOT_LARGER).await;
    }
    let total = ctx.budget.total_bytes();
    let size = u64::try_from(c.size_bytes).unwrap_or(u64::MAX);
    if size > ctx.max_original_bytes || size + JOB_OVERHEAD_BYTES > total {
        return record(ctx, finder, c, store::NOTE_NO_CHEAP_DECODE).await;
    }
    // The S3 body is buffered and copied once, so the download peaks near twice the object (as in the thumbnail job).
    let held = ctx.budget.reserve((size * 2 + JOB_OVERHEAD_BYTES).min(total)).await?;
    let bytes = Arc::new(
        ctx.storage
            .get_bytes_limited(&c.original_key, ctx.max_original_bytes)
            .await
            .context("download original")?,
    );
    let Some(kind) = formats::sniff(&bytes, &c.original_name) else {
        return record(ctx, finder, c, store::NOTE_UNDECODABLE).await;
    };
    let held = if kind == Kind::Raw {
        // Release, then reserve again (never top up in place), as the thumbnail job does for the header read of a RAW.
        drop(held);
        ctx.budget
            .reserve((size * RAW_INSPECT_FACTOR + JOB_OVERHEAD_BYTES).min(total))
            .await?
    } else {
        held
    };
    let planned = {
        let b = bytes.clone();
        tokio::task::spawn_blocking(move || plan(kind, &b))
            .await
            .context("plan task panicked")?
    };
    let plan = match planned {
        Ok(Planned::Go(p)) => p,
        Ok(Planned::Skip(note)) => return record(ctx, finder, c, note).await,
        Err(e) => {
            tracing::warn!(asset.id = %c.asset_id, error = %format!("{e:#}"), "small faces: the original's header is unreadable");
            return record(ctx, finder, c, store::NOTE_UNDECODABLE).await;
        }
    };
    let cfg = tile_config();
    let models = crate::faces::transient_bytes(m) - crate::faces::TRANSIENT_BYTES;
    let need = reserve_bytes(size, &plan, cfg.tile, models);
    if need > total {
        return record(ctx, finder, c, store::NOTE_NO_CHEAP_DECODE).await;
    }
    // Swap the provisional reservation for exactly what is needed (release first, then reserve: never top up in place, or two jobs could wait for each other).
    drop(held);
    let _held = ctx.budget.reserve(need).await?;
    let known = store::known_faces(&ctx.db, c.asset_id, m.name).await?;
    let engine = finder.engine().await?;
    let path = plan.path;
    let searched = tokio::task::spawn_blocking(move || -> Result<std::result::Result<Searched, ()>> {
        let work = match decode(&plan, &bytes) {
            Ok(w) => w,
            // A decoder that cannot read this file: nothing to retry.
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "small faces: decode failed");
                return Ok(Err(()));
            }
        };
        drop(bytes);
        drop(plan);
        search(&engine, &work, &known, &tile_config()).map(Ok)
    })
    .await
    .context("small-face task panicked")??;
    let Ok(searched) = searched else {
        return record(ctx, finder, c, store::NOTE_UNDECODABLE).await;
    };
    let n = searched.found.added.len() + searched.found.upgrades.len();
    let stored = store::store_small(
        &ctx.db,
        c.asset_id,
        m.name,
        store::VERSION,
        store::SMALL_VERSION,
        &searched.found,
        None,
    )
    .await
    .context("store small faces")?;
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let tags = [("model", m.name), ("path", path)];
    let met = metrics::global();
    met.histogram("faces.small.duration", ms, &tags);
    met.histogram("faces.small.tiles", searched.tiles as f64, &tags);
    met.histogram("faces.small.per_photo", n as f64, &tags);
    tracing::info!(
        asset.id = %c.asset_id,
        path,
        tiles = searched.tiles,
        detections = searched.detections,
        added = searched.found.added.len(),
        upgraded = searched.found.upgrades.len(),
        duration_ms = ms as u64,
        recorded = stored,
        "small faces searched"
    );
    Ok(if stored { Done::Searched(n) } else { Done::Moved })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testgen;

    fn jpeg(w: u16, h: u16, progressive: bool) -> Arc<Vec<u8>> {
        let mut spec = testgen::JpegSpec::new(w, h);
        spec.progressive = progressive;
        Arc::new(testgen::jpeg(spec))
    }

    fn go(p: Planned) -> Plan {
        match p {
            Planned::Go(p) => p,
            Planned::Skip(n) => panic!("skipped: {n}"),
        }
    }

    #[test]
    fn the_largest_reduction_inside_the_bounds_is_chosen() {
        // JPEG: 1/1, 1/2, 1/4, 1/8 of the long edge; the first that has at most 4096 px, 12.6 MP and at least 2160 px.
        let pick = |w, h, jpeg| choose(w, h, jpeg, |_| Some(())).map(|(e, d, ())| (e, d));
        assert_eq!(
            pick(4000, 3000, true),
            Some((4000, (4000, 3000))),
            "12 MP is used whole"
        );
        assert_eq!(pick(6000, 4000, true), Some((3000, (3000, 2000))));
        assert_eq!(pick(8000, 6000, true), Some((4000, (4000, 3000))));
        assert_eq!(pick(12000, 9000, true), Some((3000, (3000, 2250))));
        // Anything that averages whole numbers of pixels: 6000 / 2 = 3000, 8064 / 2 = 4032, 9000 / 3 = 3000.
        assert_eq!(pick(6000, 4000, false), Some((3000, (3000, 2000))));
        assert_eq!(pick(8064, 6048, false), Some((4032, (4032, 3024))));
        assert_eq!(pick(9000, 6000, false), Some((3000, (3000, 2000))));
        // The pixel bound, not the edge, holds a square one: 4096 x 4096 is 16.7 MP, and half of it is under the floor.
        assert_eq!(pick(4096, 3072, false), Some((4096, (4096, 3072))));
        assert_eq!(pick(4096, 4096, false), None);
        // Too small, or nothing that decodes cheaply and stays above the floor: no choice.
        assert!(choose(2000, 1500, true, |_| Some(())).is_none());
        assert!(choose(6000, 4000, true, |e| (e < MIN_WORK_EDGE).then_some(())).is_none());
        // A decode that is too dear at the first choice falls to the next reduction.
        let dear = choose(8000, 6000, false, |e| (e <= 2667).then_some(())).unwrap();
        assert_eq!(dear.0, 2667);
    }

    #[test]
    fn jpegs_are_planned_for_the_scaled_decoder_and_small_ones_are_skipped() {
        let big = go(plan(Kind::Jpeg, &jpeg(6000, 4000, false)).unwrap());
        assert_eq!((big.dims, big.path), ((3000, 2000), "jpeg_scaled"));
        assert!(big.decode_bytes <= MAX_DECODE_BYTES);
        let w = decode(&big, &jpeg(6000, 4000, false)).unwrap();
        assert_eq!((w.w, w.h, w.rgb.len()), (3000, 2000, 3000 * 2000 * 3));
        // 12 MP is decoded whole: it is the working picture itself, at the plain decode's cost.
        let twelve = go(plan(Kind::Jpeg, &jpeg(4000, 3000, false)).unwrap());
        assert_eq!((twelve.dims, twelve.path), ((4000, 3000), "full"));
        assert_eq!(twelve.decode_bytes, 12_000_000 * 5);
        // Under the floor: the preview already has most of the pixels.
        assert!(matches!(
            plan(Kind::Jpeg, &jpeg(2000, 1500, false)).unwrap(),
            Planned::Skip(n) if n == store::NOTE_NOT_LARGER
        ));
    }

    #[test]
    fn the_working_picture_is_upright_like_the_preview() {
        use crate::exif::testutil::{exif_app1, with_app1};
        // A 6000 x 4000 file that says "rotate 90 degrees clockwise" (orientation 6) is displayed 4000 x 6000: the preview is made upright, so is this.
        let app1 = exif_app1(&[(0x0112, 3, 6u16.to_le_bytes().to_vec())], &[], &[]);
        let bytes = Arc::new(with_app1(&jpeg(6000, 4000, false), &app1));
        let p = go(plan(Kind::Jpeg, &bytes).unwrap());
        assert_eq!(p.dims, (2000, 3000));
        let w = decode(&p, &bytes).unwrap();
        assert_eq!((w.w, w.h), (2000, 3000));
        // ... and the preview's size follows from the same display size, so fractions of one are fractions of the other.
        let d = imaging::derive_scaled(imaging::decode_jpeg_scaled_to(&bytes, 3000).unwrap(), 6, 6000, 4000).unwrap();
        assert_eq!((d.width, d.height), (4000, 6000));
    }

    #[test]
    fn a_progressive_jpeg_has_no_reduced_decode_that_beats_the_full_one_and_is_skipped_over_12_mp() {
        // A progressive JPEG keeps every coefficient of the full picture: for 24 MP the scaled decode is estimated above the plain one (which the thumbnail
        // job then uses), and a plain decode followed by a reduction is the full-size buffer this pass never makes. So it is skipped, with the reason.
        for (w, h) in [(6000, 4000), (12000, 8000)] {
            assert!(
                matches!(plan(Kind::Jpeg, &jpeg(w, h, true)).unwrap(), Planned::Skip(n) if n == store::NOTE_NO_CHEAP_DECODE),
                "{w}x{h}"
            );
        }
        // 12 MP is decoded whole, progressive or not.
        let p = go(plan(Kind::Jpeg, &jpeg(4000, 3000, true)).unwrap());
        assert_eq!((p.dims, p.path), ((4000, 3000), "full"));
    }

    #[test]
    fn heic_grids_are_decoded_tile_by_tile_and_a_non_grid_one_only_when_small() {
        let grid = Arc::new(testgen::grid_heic_of_size(8064, 6048, false));
        let p = go(plan(Kind::Heif, &grid).unwrap());
        assert_eq!(p.path, "heif_tiled");
        assert!(p.dims.0.max(p.dims.1) >= MIN_WORK_EDGE && p.decode_bytes <= MAX_DECODE_BYTES);
        let w = decode(&p, &grid).unwrap();
        assert_eq!((w.w, w.h), p.dims);
        let phone = Arc::new(testgen::grid_heic_of_size(4032, 3024, false));
        assert_eq!(
            go(plan(Kind::Heif, &phone).unwrap()).dims,
            (4032, 3024),
            "12 MP grid at full size"
        );
    }

    #[test]
    fn the_reservation_covers_the_larger_of_the_decode_and_the_search_and_the_big_recognizer() {
        let p = Plan {
            source: Source::RawPreview {
                offset: 0,
                orientation: 1,
                edge: 3000,
                reduced: true,
            },
            dims: (3000, 2000),
            decode_bytes: 40 << 20,
            path: "x",
        };
        let work = 3000u64 * 2000 * 3;
        let tile = tiles::tile_bytes(960);
        let r = reserve_bytes(10 << 20, &p, 960, 0);
        assert_eq!(
            r,
            JOB_OVERHEAD_BYTES + ((10 << 20) + (40 << 20) + work).max(work + tile)
        );
        assert_eq!(
            reserve_bytes(10 << 20, &p, 960, 200 << 20),
            JOB_OVERHEAD_BYTES + ((10 << 20) + (40 << 20) + work).max(work + tile + (200 << 20))
        );
        // However big the original, the reservation stays a known size: a 12.6 MP working picture, a 128 MB decode, a 30 MB file.
        let worst = Plan {
            dims: (4096, 3072),
            decode_bytes: MAX_DECODE_BYTES,
            ..p
        };
        assert!(reserve_bytes(30 << 20, &worst, 960, 0) < 260 << 20);
    }

    #[test]
    fn notes_have_metric_tags() {
        for (n, t) in [
            (store::NOTE_EDITED, "edited"),
            (store::NOTE_NOT_LARGER, "not_larger"),
            (store::NOTE_NO_CHEAP_DECODE, "no_cheap_decode"),
            (store::NOTE_UNDECODABLE, "undecodable"),
        ] {
            assert_eq!(reason_tag(n), t);
        }
    }

    fn status_kb(field: &str) -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find(|l| l.starts_with(field))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Memory and time of the pass on one file, in a process of its own (the peak is per process; docs/faces.md, "Small faces, opt in"):
    ///
    ///   FACES_SMALL_FILE=photo.jpg FACES_MODEL_DIR=models/faces cargo test --release -p cyanotype-worker faces_small::tests::measure -- --nocapture
    ///
    /// `FACES_SMALL_RECOGNIZER=file.onnx` runs an ArcFace network instead of SFace. Prints the plan, the time of each step and the peak resident growth over
    /// a worker that has its models loaded and warm and holds the original, next to what [`reserve_bytes`] would reserve for it.
    #[test]
    fn measure() {
        let Ok(path) = std::env::var("FACES_SMALL_FILE") else {
            return;
        };
        let dir = cyanotype_faces::model_dir();
        let (rec, spec) = match std::env::var("FACES_SMALL_RECOGNIZER") {
            Ok(f) => (std::path::PathBuf::from(f), cyanotype_faces::RecognizerSpec::ARCFACE),
            Err(_) => (dir.join("sface.onnx"), cyanotype_faces::RecognizerSpec::SFACE),
        };
        let bytes = Arc::new(std::fs::read(&path).unwrap());
        let name = std::path::Path::new(&path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let kind = formats::sniff(&bytes, &name).expect("a supported file");
        let engine = Engine::load_with(
            &dir.join(cyanotype_faces::DETECTOR_FILE),
            &rec,
            spec,
            crate::faces::config(1),
        )
        .unwrap();
        // Warm like a worker that has scanned: one full tile through the detector, one face crop through the recognizer (so the runtime's arenas are
        // already in the resident figure). `FACES_SMALL_COLD=1` skips it: the growth then includes the first tile's activations.
        let tile = tile_config().tile;
        if std::env::var_os("FACES_SMALL_COLD").is_none() {
            let grey = vec![128u8; (tile * tile * 3) as usize];
            for _ in 0..2 {
                let _ = engine.detector().detect(&grey, tile, tile).unwrap();
            }
            let _ = engine.recognizer().embed(&vec![128u8; 112 * 112 * 3]).unwrap();
        }
        let base_rss = status_kb("VmRSS:");
        let _ = std::fs::write("/proc/self/clear_refs", "5");
        let t = std::time::Instant::now();
        let planned = plan(kind, &bytes).unwrap();
        let plan = match planned {
            Planned::Go(p) => p,
            Planned::Skip(n) => {
                println!("SMALLFACES {name}: skipped: {n}");
                return;
            }
        };
        let plan_ms = t.elapsed().as_millis();
        let reserve = reserve_bytes(bytes.len() as u64, &plan, tile, 0);
        let t = std::time::Instant::now();
        let work = decode(&plan, &bytes).unwrap();
        let decode_ms = t.elapsed().as_millis();
        let after_decode = status_kb("VmHWM:");
        let size = bytes.len() as u64;
        drop(bytes);
        let t = std::time::Instant::now();
        let s = search(&engine, &work, &[], &tile_config()).unwrap();
        let search_ms = t.elapsed().as_millis();
        let peak = status_kb("VmHWM:");
        println!(
            "SMALLFACES {name}: {kind:?} file {} MB, path {}, working picture {}x{}, plan {plan_ms} ms, decode {decode_ms} ms, search {search_ms} ms ({} tiles, {} detections, {} fingerprinted), \
             decode peak +{} MB, whole peak +{} MB over {} MB resident, reserve would be {} MB (without the original {} MB, without the allowance {} MB)",
            size >> 20,
            plan.path,
            work.w,
            work.h,
            s.tiles,
            s.detections,
            s.found.added.len(),
            (after_decode - base_rss) / 1024,
            (peak - base_rss) / 1024,
            base_rss / 1024,
            reserve >> 20,
            (reserve - size) >> 20,
            (reserve - size - JOB_OVERHEAD_BYTES) >> 20,
        );
    }
}
