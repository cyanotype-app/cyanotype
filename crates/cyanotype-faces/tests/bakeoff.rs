//! The face-model bake-off behind docs/faces.md: how well do the candidate models tell people apart, and how small a face can the
//! detector still find and the recognizer still match?
//!
//!   scripts/fetch-face-eval-set.sh models/face-eval        # the 8 public-domain photos per person (tests/eval/faces.tsv)
//!   MODELS=faces scripts/fetch-models.sh                   # the shipped models; LOCK=models/faces-bakeoff.lock for the other candidates
//!   FACES_MODEL_DIR=models/faces FACES_EVAL_DIR=models/face-eval \
//!     cargo test --release -p cyanotype-faces --test bakeoff -- --ignored --nocapture
//!
//! The opt-in InsightFace recognizers (docs/faces.md, "Better recognizers, opt in") are measured too when their files are in
//! `FACES_MODEL_DIR`: `arcface_mbf_w600k.onnx` (buffalo_s) and `arcface_r50_w600k.onnx` (buffalo_l), the same bytes the worker downloads
//! (`apps/worker/src/face_download.rs` pins their sha256). Nothing fetches them, in CI or here: put them there yourself, from the
//! InsightFace v0.7 release zips or the Hugging Face mirror the worker uses. They are for the licence's "non-commercial research" use
//! only. Without them the test is what it always was.
//!
//! Three measurements, each printed as a table:
//!  1. Verification: the largest face of every photo is fingerprinted; every pair of photos of one person is a genuine pair and
//!     every pair of different people an impostor pair. The true-accept rate (TAR) is read at a fixed false-match rate (FMR).
//!     (1b, printed with it: the same, with every photo scaled down until its face is 32 px, then 24 px on its shorter side and the face found
//!     again on the small picture, which is how much a small face costs each recognizer.)
//!  2. Small faces: portraits are cut down to a face of a chosen size, pasted onto 1440 x 1080 canvases (the size of a stored
//!     preview) with a synthetic textured background, and the detector is asked to find them at several input sizes. Recall is
//!     measured against the box the same detector found on the full-size photo, so what it says is "how much does shrinking the
//!     face cost", and each found face is fingerprinted and compared with the full-size photo's fingerprint.
//!  3. Speed per call and false detections on canvases without faces are in `examples/bench.rs`.
//!  4. `small_faces` (docs/faces.md, "Small faces, opt in"): the same kind of canvases at the size of an original (6000 x 4000, 4000 x 3000, 8000 x 6000)
//!     with faces of 8 to 32 px *in the 1440 px preview*, searched by the preview pass alone and then with the tiled pass over the working picture the worker
//!     would decode (`--test bakeoff small_faces`; it needs the photos at up to 2400 px: the faces are bigger than 32 px in the original).
//!
//! A fourth test, `clustering`, calibrates People (docs/faces.md, "People"): the thresholds of `cyanotype_core::people_math`, read off
//! the same photos (`--test bakeoff clustering`).
//!
//! Skipped (the test passes at once) unless both directories are set.
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use cyanotype_faces::{
    Detection, Detector, DetectorConfig, Engine, EngineConfig, Recognizer, RecognizerSpec, align, cosine, iou,
    tiles::{self, Known, TileConfig},
};
use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};

const LIST: &str = include_str!("eval/faces.tsv");
/// The longest side a photo is analysed at: the evaluation photos are stored at their originals, the app stores previews of up
/// to 1440 px; 960 is what the Commons thumbnails the set was chosen with were.
const PHOTO_LONG_EDGE: u32 = 960;

struct Photo {
    file: String,
    person: String,
    w: u32,
    h: u32,
    rgb: Vec<u8>,
}

fn resize(rgb: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    let src = ImageRef::new(w, h, rgb, PixelType::U8x3).unwrap();
    let mut dst = Image::new(nw, nh, PixelType::U8x3);
    let alg = if nw < w {
        ResizeAlg::Convolution(FilterType::Bilinear)
    } else {
        ResizeAlg::Convolution(FilterType::CatmullRom)
    };
    Resizer::new()
        .resize(&src, &mut dst, &ResizeOptions::new().resize_alg(alg))
        .unwrap();
    dst.into_vec()
}

fn load_photos(dir: &Path) -> Vec<Photo> {
    load_photos_at(dir, PHOTO_LONG_EDGE)
}

/// The evaluation photos, none longer than `long_edge` px.
fn load_photos_at(dir: &Path, long_edge: u32) -> Vec<Photo> {
    let mut out = Vec::new();
    for line in LIST.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let img = image::open(dir.join(f[0]))
            .unwrap_or_else(|e| panic!("{}: {e}", f[0]))
            .to_rgb8();
        let (w, h) = img.dimensions();
        let long = w.max(h);
        let (rgb, w, h) = if long > long_edge {
            let s = long_edge as f32 / long as f32;
            let (nw, nh) = (
                ((w as f32 * s).round() as u32).max(1),
                ((h as f32 * s).round() as u32).max(1),
            );
            (resize(img.as_raw(), w, h, nw, nh), nw, nh)
        } else {
            (img.into_raw(), w, h)
        };
        out.push(Photo {
            file: f[0].to_string(),
            person: f[1].to_string(),
            w,
            h,
            rgb,
        });
    }
    out
}

/// The strongest, largest face.
fn main_face(dets: &[Detection]) -> Option<&Detection> {
    dets.iter()
        .max_by(|a, b| (a.score * a.area()).total_cmp(&(b.score * b.area())))
}

/// The smallest threshold-free summary: the TAR at a false-match rate, with the threshold that gives it.
fn tar_at_fmr(genuine: &[f32], impostor: &[f32], fmr: f64) -> (f64, f32) {
    let mut imp = impostor.to_vec();
    imp.sort_by(|a, b| b.total_cmp(a));
    let allowed = (fmr * imp.len() as f64).floor() as usize;
    // At most `allowed` impostor pairs may score above the threshold.
    let thr = imp.get(allowed).copied().unwrap_or(f32::NEG_INFINITY);
    let tar = genuine.iter().filter(|g| **g > thr).count() as f64 / genuine.len() as f64;
    (tar, thr)
}

fn auc(genuine: &[f32], impostor: &[f32]) -> f64 {
    let mut imp = impostor.to_vec();
    imp.sort_by(f32::total_cmp);
    let mut wins = 0.0;
    for g in genuine {
        let below = imp.partition_point(|x| x < g);
        let upto = imp.partition_point(|x| x <= g);
        wins += below as f64 + 0.5 * (upto - below) as f64;
    }
    wins / (genuine.len() as f64 * imp.len() as f64)
}

struct Pairs {
    genuine: Vec<f32>,
    impostor: Vec<f32>,
}

fn pairs(people: &[&str], emb: &[Vec<f32>]) -> Pairs {
    let (mut genuine, mut impostor) = (Vec::new(), Vec::new());
    for i in 0..emb.len() {
        for j in i + 1..emb.len() {
            let c = cosine(&emb[i], &emb[j]);
            if people[i] == people[j] {
                genuine.push(c);
            } else {
                impostor.push(c);
            }
        }
    }
    Pairs { genuine, impostor }
}

// ---- synthetic canvases --------------------------------------------------------------------------------------------------

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32) / (1u64 << 24) as f32
    }
}

/// A smooth, cluttered, face-free background: coarse random colour cells interpolated up, plus fine noise.
fn background(w: u32, h: u32, seed: u64) -> Vec<u8> {
    let mut rng = Lcg(seed);
    let (gw, gh) = (36u32, 27u32);
    let coarse: Vec<u8> = (0..gw * gh * 3).map(|_| (50.0 + rng.next() * 150.0) as u8).collect();
    let mut px = resize(&coarse, gw, gh, w, h);
    for v in px.iter_mut() {
        *v = (f32::from(*v) + (rng.next() - 0.5) * 24.0).clamp(0.0, 255.0) as u8;
    }
    px
}

fn blit(canvas: &mut [u8], cw: u32, patch: &[u8], pw: u32, ph: u32, x: u32, y: u32) {
    for row in 0..ph {
        let dst = ((y + row) * cw + x) as usize * 3;
        let src = (row * pw) as usize * 3;
        canvas[dst..dst + pw as usize * 3].copy_from_slice(&patch[src..src + pw as usize * 3]);
    }
}

struct Source<'a> {
    photo: &'a Photo,
    det: Detection,
    embedding: Vec<f32>,
}

struct Pasted {
    source: usize,
    gt: [f32; 4],
}

const CANVAS_W: u32 = 1440;
const CANVAS_H: u32 = 1080;

/// A canvas with up to six faces of shortest side `size` px, one in each cell of a 3 x 2 grid, at a random place in its cell.
fn canvas(sources: &[Source], picks: &[usize], size: f32, seed: u64) -> (Vec<u8>, Vec<Pasted>) {
    canvas_sized(sources, picks, size, CANVAS_W, CANVAS_H, seed)
}

/// [`canvas`] of `cw` x `ch` pixels.
fn canvas_sized(sources: &[Source], picks: &[usize], size: f32, cw: u32, ch: u32, seed: u64) -> (Vec<u8>, Vec<Pasted>) {
    let mut rng = Lcg(seed);
    let mut px = background(cw, ch, seed ^ 0x9e37);
    let mut pasted = Vec::new();
    let (cell_w, cell_h) = (cw / 3, ch / 2);
    for (cell, &si) in picks.iter().enumerate().take(6) {
        let s = &sources[si];
        let b = s.det.bbox;
        // The face and as much of its surroundings as the photo has, up to the face's own size on each side.
        let (x0, y0) = ((b[0] - b[2]).max(0.0), (b[1] - b[3]).max(0.0));
        let (x1, y1) = (
            (b[0] + 2.0 * b[2]).min(s.photo.w as f32),
            (b[1] + 2.0 * b[3]).min(s.photo.h as f32),
        );
        let (rw, rh) = ((x1 - x0).floor() as u32, (y1 - y0).floor() as u32);
        let scale = size / b[2].min(b[3]);
        let (pw, ph) = (
            ((rw as f32 * scale).round() as u32).max(2),
            ((rh as f32 * scale).round() as u32).max(2),
        );
        if pw >= cell_w || ph >= cell_h {
            continue;
        }
        let mut region = Vec::with_capacity((rw * rh * 3) as usize);
        for y in 0..rh {
            let o = ((y0 as u32 + y) * s.photo.w + x0 as u32) as usize * 3;
            region.extend_from_slice(&s.photo.rgb[o..o + rw as usize * 3]);
        }
        let patch = resize(&region, rw, rh, pw, ph);
        let (cx, cy) = ((cell as u32 % 3) * cell_w, (cell as u32 / 3) * cell_h);
        let px_x = cx + (rng.next() * (cell_w - pw) as f32) as u32;
        let px_y = cy + (rng.next() * (cell_h - ph) as f32) as u32;
        blit(&mut px, cw, &patch, pw, ph, px_x, px_y);
        pasted.push(Pasted {
            source: si,
            gt: [
                (b[0] - x0) * scale + px_x as f32,
                (b[1] - y0) * scale + px_y as f32,
                b[2] * scale,
                b[3] * scale,
            ],
        });
    }
    (px, pasted)
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

#[test]
#[ignore = "needs the models and the evaluation photos (see the top of this file)"]
fn bakeoff() {
    let (Some(eval), models) = (
        std::env::var_os("FACES_EVAL_DIR").map(PathBuf::from),
        cyanotype_faces::model_dir(),
    ) else {
        eprintln!("FACES_EVAL_DIR is not set: skipped");
        return;
    };
    if !cyanotype_faces::models_installed(&models) {
        eprintln!("no models in {}: skipped", models.display());
        return;
    }
    let photos = load_photos(&eval);
    let mut people: Vec<&str> = photos.iter().map(|p| p.person.as_str()).collect();
    people.sort_unstable();
    people.dedup();
    println!(
        "\n== evaluation set: {} photos of {} people",
        photos.len(),
        people.len()
    );

    let rss0 = rss_kb();
    let detector = Detector::load(&models.join("yunet.onnx"), 2, DetectorConfig::default()).unwrap();
    let mut variants: Vec<(String, Recognizer)> = Vec::new();
    for file in ["sface.onnx", "sface_int8.onnx"] {
        if models.join(file).exists() {
            variants.push((file.to_string(), Recognizer::load(&models.join(file), 2).unwrap()));
        }
    }
    // The opt-in recognizers, only when someone has put them there.
    for file in ["arcface_mbf_w600k.onnx", "arcface_r50_w600k.onnx"] {
        if models.join(file).exists() {
            let rec = Recognizer::load_with(&models.join(file), 2, RecognizerSpec::ARCFACE).unwrap();
            variants.push((file.to_string(), rec));
        }
    }
    println!(
        "resident memory: {} MB before loading, {} MB with the models loaded",
        rss0 / 1024,
        rss_kb() / 1024
    );

    // Detect once; every recognizer variant sees the same crops.
    let mut kept: Vec<(usize, Detection)> = Vec::new();
    let mut missed = Vec::new();
    for (i, p) in photos.iter().enumerate() {
        let dets = detector.detect(&p.rgb, p.w, p.h).unwrap();
        match main_face(&dets) {
            Some(d) => kept.push((i, *d)),
            None => missed.push(p.file.clone()),
        }
    }
    println!(
        "faces found in {} of {} photos (missed: {:?})",
        kept.len(),
        photos.len(),
        missed
    );
    let crops: Vec<Vec<u8>> = kept
        .iter()
        .map(|(i, d)| align::align(&photos[*i].rgb, photos[*i].w, photos[*i].h, &d.landmarks).unwrap())
        .collect();
    let who: Vec<&str> = kept.iter().map(|(i, _)| photos[*i].person.as_str()).collect();

    println!("\n== 1. verification (largest face per photo, aligned to the ArcFace template)");
    println!(
        "{:<22} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "recognizer", "genuine", "impostor", "TAR@1e-2", "TAR@1e-3", "thr@1e-3", "AUC"
    );
    let mut operating: Option<f32> = None;
    let mut embeddings_first: Vec<Vec<f32>> = Vec::new();
    for (name, rec) in &variants {
        let t = Instant::now();
        let emb: Vec<Vec<f32>> = crops.iter().map(|c| rec.embed(c).unwrap()).collect();
        let ms = t.elapsed().as_secs_f64() * 1000.0 / crops.len() as f64;
        let pr = pairs(&who, &emb);
        let (t2, _) = tar_at_fmr(&pr.genuine, &pr.impostor, 1e-2);
        let (t3, thr3) = tar_at_fmr(&pr.genuine, &pr.impostor, 1e-3);
        println!(
            "{:<22} {:>9} {:>9} {:>8.1}% {:>8.1}% {:>9.3} {:>9.4}   ({ms:.1} ms per face)",
            name,
            pr.genuine.len(),
            pr.impostor.len(),
            t2 * 100.0,
            t3 * 100.0,
            thr3,
            auc(&pr.genuine, &pr.impostor)
        );
        // At OpenCV's published SFace cosine threshold (SFace's scale only):
        let hit = |v: &[f32], thr: f32| v.iter().filter(|x| **x >= thr).count() as f64 / v.len() as f64;
        if name.starts_with("sface") {
            println!(
                "{:<22} at the published threshold 0.363: TAR {:.1}%, FMR {:.3}%",
                "",
                hit(&pr.genuine, 0.363) * 100.0,
                hit(&pr.impostor, 0.363) * 100.0
            );
        }
        if operating.is_none() {
            // The worst genuine pairs and the best impostor pairs, by file: a mislabelled photo shows up here.
            let files: Vec<&str> = kept.iter().map(|(i, _)| photos[*i].file.as_str()).collect();
            let mut genu = Vec::new();
            let mut imp = Vec::new();
            for i in 0..emb.len() {
                for j in i + 1..emb.len() {
                    let c = cosine(&emb[i], &emb[j]);
                    if who[i] == who[j] {
                        genu.push((c, files[i], files[j]))
                    } else {
                        imp.push((c, files[i], files[j]))
                    }
                }
            }
            genu.sort_by(|a, b| a.0.total_cmp(&b.0));
            imp.sort_by(|a, b| b.0.total_cmp(&a.0));
            println!("  lowest genuine pairs: {:?}", &genu[..6.min(genu.len())]);
            println!("  highest impostor pairs: {:?}", &imp[..6.min(imp.len())]);
            operating = Some(thr3);
            embeddings_first = emb.clone();
        }
        // Channel-order sanity check: the same crops fed as BGR must be clearly worse if RGB is right.
        if name == "sface.onnx" {
            let swapped: Vec<Vec<f32>> = crops
                .iter()
                .map(|c| {
                    let mut s = c.clone();
                    s.as_chunks_mut::<3>().0.iter_mut().for_each(|p| p.swap(0, 2));
                    rec.embed(&s).unwrap()
                })
                .collect();
            let sp = pairs(&who, &swapped);
            let (t3s, _) = tar_at_fmr(&sp.genuine, &sp.impostor, 1e-3);
            println!(
                "{:<22} (check: the same crops as BGR give TAR@1e-3 {:.1}%)",
                "",
                t3s * 100.0
            );
        }
    }
    // 1b. The same photos, each scaled down until its face is `px` on the shorter side, the face found again on the small picture and
    // aligned (a face that is small in the photo, not a crop pasted on a canvas as in 2). TAR at FMR 1e-3 with the threshold of that
    // condition's own impostor pairs, so the columns compare how well each recognizer still separates people, not a fixed cosine.
    println!("\n== 1b. verification with the face scaled down to a shorter side of N px (as found = the table above)");
    let sizes_px = [32.0f32, 24.0];
    let mut shrunk: Vec<(f32, Vec<usize>, Vec<Vec<u8>>)> = Vec::new();
    for &px in &sizes_px {
        let (mut idx, mut crops_px) = (Vec::new(), Vec::new());
        for (k, (i, d)) in kept.iter().enumerate() {
            let p = &photos[*i];
            let s = (px / d.min_side()).min(1.0);
            let (nw, nh) = (
                ((p.w as f32 * s).round() as u32).max(8),
                ((p.h as f32 * s).round() as u32).max(8),
            );
            let small = resize(&p.rgb, p.w, p.h, nw, nh);
            if let Some(d2) = main_face(&detector.detect(&small, nw, nh).unwrap())
                && let Some(c) = align::align(&small, nw, nh, &d2.landmarks)
            {
                idx.push(k);
                crops_px.push(c);
            }
        }
        shrunk.push((px, idx, crops_px));
    }
    println!(
        "{:<26} {:>12} {:>12} {:>12}   (photos with the face found again: {})",
        "recognizer",
        "as found",
        "32 px",
        "24 px",
        shrunk
            .iter()
            .map(|(px, idx, _)| format!("{px} px: {}", idx.len()))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (name, rec) in &variants {
        let emb: Vec<Vec<f32>> = crops.iter().map(|c| rec.embed(c).unwrap()).collect();
        let pr = pairs(&who, &emb);
        let mut cells = vec![format!("{:.1}%", tar_at_fmr(&pr.genuine, &pr.impostor, 1e-3).0 * 100.0)];
        for (_, idx, cr) in &shrunk {
            let emb: Vec<Vec<f32>> = cr.iter().map(|c| rec.embed(c).unwrap()).collect();
            let w: Vec<&str> = idx.iter().map(|k| who[*k]).collect();
            let pr = pairs(&w, &emb);
            cells.push(format!("{:.1}%", tar_at_fmr(&pr.genuine, &pr.impostor, 1e-3).0 * 100.0));
        }
        println!("{name:<26} {:>12} {:>12} {:>12}", cells[0], cells[1], cells[2]);
    }
    let thr = operating.unwrap_or(0.363);

    println!(
        "\n== 2. small faces on 1440 x 1080 canvases (six faces each; threshold for \"same person\" = {thr:.3}, the first recognizer's @1e-3)"
    );
    // Sources: photos whose face is sharp and confident at full size.
    let (rec0_name, rec0) = &variants[0];
    let sources: Vec<Source> = kept
        .iter()
        .zip(&embeddings_first)
        .filter(|((_, d), _)| d.score >= 0.9)
        .map(|((i, d), e)| Source {
            photo: &photos[*i],
            det: *d,
            embedding: e.clone(),
        })
        .collect();
    println!(
        "{} source faces (recognizer {rec0_name}); detector input sizes are the long edge of the canvas",
        sources.len()
    );
    let configs: Vec<(&str, DetectorConfig)> = vec![
        (
            "640",
            DetectorConfig {
                long_edge: 640,
                ..DetectorConfig::default()
            },
        ),
        (
            "960",
            DetectorConfig {
                long_edge: 960,
                ..DetectorConfig::default()
            },
        ),
        (
            "1280",
            DetectorConfig {
                long_edge: 1280,
                ..DetectorConfig::default()
            },
        ),
        (
            "1440",
            DetectorConfig {
                long_edge: 1440,
                ..DetectorConfig::default()
            },
        ),
        (
            "1920 (x1.33 up)",
            DetectorConfig {
                long_edge: 1920,
                max_scale: 2.0,
                ..DetectorConfig::default()
            },
        ),
    ];
    let detectors: Vec<Detector> = configs
        .iter()
        .map(|(_, c)| Detector::load(&models.join("yunet.onnx"), 2, *c).unwrap())
        .collect();
    let sizes = [12.0f32, 16.0, 20.0, 24.0, 32.0, 40.0, 48.0, 64.0, 96.0];
    let mut recall_rows = Vec::new();
    let mut match_rows = Vec::new();
    let mut ms_per_cfg = vec![0.0f64; configs.len()];
    let mut canvases_run = 0usize;
    for &size in &sizes {
        let mut found = vec![0usize; configs.len()];
        let mut total = vec![0usize; configs.len()];
        let mut false_dets = vec![0usize; configs.len()];
        let mut canv = 0usize;
        // Cosines of the found faces with their own full-size fingerprint, for the 960 configuration.
        let mut cos: Vec<f32> = Vec::new();
        // Sources whose face is big enough that shrinking it to `size` is a shrink.
        let usable: Vec<usize> = (0..sources.len())
            .filter(|i| sources[*i].det.bbox[2].min(sources[*i].det.bbox[3]) >= size)
            .collect();
        for (k, chunk) in usable.chunks(6).enumerate() {
            let (px, pasted) = canvas(&sources, chunk, size, 1000 + k as u64 + size as u64 * 7919);
            canv += 1;
            for (ci, det) in detectors.iter().enumerate() {
                let t = Instant::now();
                let dets = det.detect(&px, CANVAS_W, CANVAS_H).unwrap();
                ms_per_cfg[ci] += t.elapsed().as_secs_f64() * 1000.0;
                let mut used = vec![false; dets.len()];
                for p in &pasted {
                    total[ci] += 1;
                    let best = dets
                        .iter()
                        .enumerate()
                        .map(|(j, d)| (j, iou(&d.bbox, &p.gt)))
                        .filter(|(_, v)| *v >= 0.3)
                        .max_by(|a, b| a.1.total_cmp(&b.1));
                    if let Some((j, _)) = best {
                        found[ci] += 1;
                        used[j] = true;
                        if configs[ci].0 == "960"
                            && let Some(crop) = align::align(&px, CANVAS_W, CANVAS_H, &dets[j].landmarks)
                        {
                            let e = rec0.embed(&crop).unwrap();
                            cos.push(cosine(&e, &sources[p.source].embedding));
                        }
                    }
                }
                false_dets[ci] += used.iter().filter(|u| !**u).count();
            }
        }
        canvases_run += canv * configs.len();
        recall_rows.push((size, total[0], found.clone(), false_dets.clone(), canv));
        let n = cos.len().max(1) as f32;
        let mean = cos.iter().sum::<f32>() / n;
        let above = cos.iter().filter(|c| **c >= thr).count() as f32 / n;
        match_rows.push((size, cos.len(), mean, above));
    }
    let _ = canvases_run;
    print!("{:>7} {:>7}", "face px", "faces");
    for (n, _) in &configs {
        print!(" {:>16}", format!("recall @ {n}"));
    }
    println!();
    for (size, total, found, _, _) in &recall_rows {
        print!("{:>7} {:>7}", size, total);
        for f in found {
            print!(" {:>15.1}%", *f as f64 * 100.0 / (*total).max(1) as f64);
        }
        println!();
    }
    print!("{:>15}", "false dets/canv");
    for (ci, _) in configs.iter().enumerate() {
        let (f, c): (usize, usize) = recall_rows.iter().fold((0, 0), |a, r| (a.0 + r.3[ci], a.1 + r.4));
        print!(" {:>16.2}", f as f64 / c.max(1) as f64);
    }
    println!();
    print!("{:>15}", "ms per canvas");
    for (ci, _) in configs.iter().enumerate() {
        let c: usize = recall_rows.iter().map(|r| r.4).sum();
        print!(" {:>16.0}", ms_per_cfg[ci] / c.max(1) as f64);
    }
    println!("   (2 threads, includes this run's contention)");
    println!("\nfingerprint of a found small face against the same face at full size (detector input 960):");
    println!(
        "{:>7} {:>7} {:>10} {:>14}",
        "face px",
        "faces",
        "mean cos",
        format!("share >= {thr:.2}")
    );
    for (size, n, mean, above) in &match_rows {
        println!("{:>7} {:>7} {:>10.3} {:>13.1}%", size, n, mean, above * 100.0);
    }
    println!("\nresident memory at the end: {} MB", rss_kb() / 1024);
}

// ---- People: calibrating the grouping thresholds -----------------------------------------------------------------------------

/// Pairwise precision and recall of a grouping against the truth, over all pairs of faces.
fn pair_scores(groups: &[Vec<usize>], who: &[&str]) -> (f64, f64) {
    let mut together = std::collections::HashSet::new();
    for g in groups {
        for (a, &i) in g.iter().enumerate() {
            for &j in &g[a + 1..] {
                together.insert((i.min(j), i.max(j)));
            }
        }
    }
    let right = together.iter().filter(|(i, j)| who[*i] == who[*j]).count();
    let mut same = 0;
    for i in 0..who.len() {
        for j in i + 1..who.len() {
            same += usize::from(who[i] == who[j]);
        }
    }
    (
        right as f64 / together.len().max(1) as f64,
        right as f64 / same.max(1) as f64,
    )
}

#[test]
#[ignore = "needs the models and the evaluation photos (see the top of this file)"]
fn clustering() {
    use cyanotype_core::people_math::{self as pm, Node};
    let (Some(eval), models) = (
        std::env::var_os("FACES_EVAL_DIR").map(PathBuf::from),
        cyanotype_faces::model_dir(),
    ) else {
        eprintln!("FACES_EVAL_DIR is not set: skipped");
        return;
    };
    if !cyanotype_faces::models_installed(&models) {
        eprintln!("no models in {}: skipped", models.display());
        return;
    }
    let photos = load_photos(&eval);
    let detector = Detector::load(&models.join("yunet.onnx"), 2, DetectorConfig::default()).unwrap();
    let rec = Recognizer::load(&models.join("sface.onnx"), 2).unwrap();
    let mut who: Vec<&str> = Vec::new();
    let mut emb: Vec<Vec<f32>> = Vec::new();
    for p in &photos {
        let dets = detector.detect(&p.rgb, p.w, p.h).unwrap();
        if let Some(d) = main_face(&dets) {
            let crop = align::align(&p.rgb, p.w, p.h, &d.landmarks).unwrap();
            who.push(p.person.as_str());
            emb.push(rec.embed(&crop).unwrap());
        }
    }
    let n = emb.len();
    let mut names: Vec<&str> = who.clone();
    names.sort_unstable();
    names.dedup();
    println!(
        "\n== People: {n} faces of {} people (one face per photo, so every face is its own photo)",
        names.len()
    );

    // 1. The pair similarities: how far into the genuine and impostor distributions each threshold cuts.
    let pr = pairs(&who, &emb);
    let mut imp = pr.impostor.clone();
    imp.sort_by(|a, b| b.total_cmp(a));
    println!(
        "\n-- 1. pairs: {} genuine, {} impostor. Impostor maxima: {:?}",
        pr.genuine.len(),
        imp.len(),
        &imp[..6]
    );
    println!(
        "{:>6} {:>12} {:>16} {:>22}",
        "cos >=", "genuine kept", "impostor pairs", "impostor per 1e6 pairs"
    );
    for t in [0.30f32, 0.35, 0.40, 0.45, 0.50, 0.55, 0.60, 0.65] {
        let g = pr.genuine.iter().filter(|x| **x >= t).count();
        let i = imp.iter().filter(|x| **x >= t).count();
        println!(
            "{t:>6.2} {:>11.1}% {i:>16} {:>22.0}",
            g as f64 * 100.0 / pr.genuine.len() as f64,
            i as f64 * 1e6 / imp.len() as f64
        );
    }
    // The tail of the impostor distribution, fitted as an exponential above the 95th percentile, to say what a library much
    // bigger than this set sees: the chance that at least one of M strangers is above t.
    let q95 = imp[imp.len() / 20];
    let tail: Vec<f32> = imp.iter().copied().filter(|x| *x >= q95).collect();
    let lambda = 1.0 / (tail.iter().map(|x| (x - q95) as f64).sum::<f64>() / tail.len() as f64);
    println!("impostor tail above {q95:.3} (top 5 %): exponential, rate {lambda:.1} per unit cosine");
    println!(
        "chance that at least one of M strangers' faces is above t:\n{:>6} {:>10} {:>10} {:>10}",
        "cos >=", "M=100", "M=1000", "M=10000"
    );
    for t in [0.40f32, 0.45, 0.50, 0.55, 0.60] {
        let p = 0.05 * (-lambda * (t - q95) as f64).exp();
        let any = |m: f64| 1.0 - (1.0 - p).powf(m);
        println!(
            "{t:>6.2} {:>10.4} {:>10.4} {:>10.4}",
            any(100.0),
            any(1000.0),
            any(10000.0)
        );
    }

    // 2. A new face meeting the people already known (leave one out): the nearest face of each other person decides.
    println!("\n-- 2. a new face against everyone else's faces (leave one out); right / wrong / left alone");
    println!(
        "{:>6} {:>7} {:>8} {:>8} {:>8}",
        "assign", "margin", "right", "wrong", "alone"
    );
    for margin in [0.0f32, 0.08] {
        for t in [0.40f32, 0.45, 0.50, 0.55, 0.60, 0.65] {
            let (mut right, mut wrong, mut alone) = (0, 0, 0);
            for i in 0..n {
                // A person with no other face cannot be found: not a case of this test.
                if !who.iter().enumerate().any(|(j, w)| j != i && *w == who[i]) {
                    continue;
                }
                let neigh: Vec<(&str, f32)> = (0..n)
                    .filter(|j| *j != i)
                    .map(|j| (who[j], pm::dot(&emb[i], &emb[j])))
                    .collect();
                match pm::choose_person(&neigh, &Default::default(), t, margin) {
                    Some(p) if p == who[i] => right += 1,
                    Some(_) => wrong += 1,
                    None => alone += 1,
                }
            }
            let tot = (right + wrong + alone) as f64;
            println!(
                "{t:>6.2} {margin:>7.2} {:>7.1}% {:>7.1}% {:>7.1}%",
                right as f64 * 100.0 / tot,
                wrong as f64 * 100.0 / tot,
                alone as f64 * 100.0 / tot
            );
        }
    }

    // 3. Suggestions: a face against the centre of each person's other faces.
    println!("\n-- 3. \"Is this X?\": a face against the centre of a person's other faces (every face, every person)");
    println!(
        "{:>8} {:>10} {:>12} {:>12}",
        "suggest", "right", "suggested", "precision"
    );
    for t in [0.30f32, 0.35, 0.40, 0.45, 0.50] {
        let (mut hit, mut shown, mut total_right) = (0, 0, 0);
        for i in 0..n {
            for &p in &names {
                let others: Vec<&[f32]> = (0..n)
                    .filter(|j| *j != i && who[*j] == p)
                    .map(|j| emb[j].as_slice())
                    .collect();
                let Some(c) = pm::centre(others) else { continue };
                let mine = who[i] == p;
                total_right += usize::from(mine);
                if pm::dot(&emb[i], &c) >= t {
                    shown += 1;
                    hit += usize::from(mine);
                }
            }
        }
        println!(
            "{t:>8.2} {:>9.1}% {shown:>12} {:>11.1}%",
            hit as f64 * 100.0 / total_right as f64,
            hit as f64 * 100.0 / shown.max(1) as f64
        );
    }

    // 4. Grouping all the faces at once. Single-link components for contrast, then the rule over a grid.
    println!(
        "\n-- 4. grouping every face (pairwise precision / recall over all {} pairs; groups of 3 or more; the biggest group)",
        n * (n - 1) / 2
    );
    let nodes: Vec<Node> = emb
        .iter()
        .enumerate()
        .map(|(i, e)| Node {
            embedding: e,
            photo: i as u32,
        })
        .collect();
    let edges_at = |t: f32| -> Vec<(f32, u32, u32)> {
        let mut v = Vec::new();
        for i in 0..n {
            for j in i + 1..n {
                let s = pm::dot(&emb[i], &emb[j]);
                if s >= t {
                    v.push((s, i as u32, j as u32));
                }
            }
        }
        v
    };
    println!(
        "{:<26} {:>9} {:>9} {:>8} {:>8} {:>8}",
        "rule", "precision", "recall", "groups", "of 3+", "biggest"
    );
    let report = |label: String, groups: &[Vec<usize>]| {
        let (p, r) = pair_scores(groups, &who);
        println!(
            "{label:<26} {:>8.1}% {:>8.1}% {:>8} {:>8} {:>8}",
            p * 100.0,
            r * 100.0,
            groups.len(),
            groups.iter().filter(|g| g.len() >= 3).count(),
            groups.iter().map(Vec::len).max().unwrap_or(0)
        );
    };
    for t in [0.40f32, 0.45, 0.50, 0.55, 0.60] {
        // Single link: a merge threshold of -1 lets every edge join (the photos are all different).
        let mut e = edges_at(t);
        report(format!("single link at {t:.2}"), &pm::group(&nodes, &mut e, -1.0));
    }
    for link in [0.40f32, 0.45, 0.50, 0.55] {
        for merge in [0.30f32, 0.35, 0.40, 0.45, 0.50] {
            if merge > link {
                continue;
            }
            let mut e = edges_at(link);
            report(
                format!("link {link:.2} centre {merge:.2}"),
                &pm::group(&nodes, &mut e, merge),
            );
        }
    }
    // 5. A whole group against a whole person (the join of a new group to a known person): halves of each person's faces.
    {
        let (mut same, mut diff) = (Vec::new(), Vec::new());
        let halves: Vec<(&str, Vec<f32>, Vec<f32>)> = names
            .iter()
            .filter_map(|p| {
                let mine: Vec<&[f32]> = (0..n).filter(|j| who[*j] == *p).map(|j| emb[j].as_slice()).collect();
                if mine.len() < 4 {
                    return None;
                }
                let (a, b) = (mine.iter().step_by(2), mine.iter().skip(1).step_by(2));
                Some((*p, pm::centre(a.copied())?, pm::centre(b.copied())?))
            })
            .collect();
        for (i, (pi, ai, _)) in halves.iter().enumerate() {
            for (j, (pj, _, bj)) in halves.iter().enumerate() {
                let c = pm::dot(ai, bj);
                if i == j {
                    same.push(c);
                } else if pi != pj {
                    diff.push(c);
                }
            }
        }
        same.sort_by(f32::total_cmp);
        diff.sort_by(|a, b| b.total_cmp(a));
        println!(
            "\n-- 5. centre of half a person's faces against the centre of the other half ({} people), against other people's ({} pairs)",
            same.len(),
            diff.len()
        );
        println!(
            "same person: lowest {:?}; different people: highest {:?}",
            &same[..3.min(same.len())],
            &diff[..3.min(diff.len())]
        );
    }

    let mut e = edges_at(pm::LINK);
    let shipped = pm::group(&nodes, &mut e, pm::MERGE);
    println!(
        "\nshipped (LINK {}, MERGE {}): groups of {} faces or more:",
        pm::LINK,
        pm::MERGE,
        pm::MIN_FACES
    );
    for g in shipped.iter().filter(|g| pm::big_enough(g.len(), g.len())) {
        let mut count: std::collections::BTreeMap<&str, usize> = Default::default();
        for i in g {
            *count.entry(who[*i]).or_default() += 1;
        }
        let top = count.values().max().copied().unwrap_or(0);
        println!("  {} faces, {} of one person, {} people", g.len(), top, count.len());
    }
    let mut per_person: std::collections::BTreeMap<&str, std::collections::BTreeSet<usize>> = Default::default();
    for (gi, g) in shipped
        .iter()
        .enumerate()
        .filter(|(_, g)| pm::big_enough(g.len(), g.len()))
    {
        for i in g {
            per_person.entry(who[*i]).or_default().insert(gi);
        }
    }
    println!(
        "  {} of {} people are in a group of their own; split over more than one group: {}",
        per_person.len(),
        names.len(),
        per_person.values().filter(|s| s.len() > 1).count()
    );
}

// ---- Small faces, opt in: the tiled pass over the working picture -----------------------------------------------------------------

/// The faces of one canvas after the preview pass alone ("A") and after the tiled pass too ("A+B"), against the ground truth.
#[derive(Default, Clone)]
struct SmallRow {
    faces: usize,
    /// Found at all / found and fingerprinted / fingerprinted within the same-person threshold of the full-size fingerprint, per recognizer.
    found: [usize; 2],
    fingerprinted: [usize; 2],
    usable: [[usize; 3]; 2],
    /// Boxes that match no pasted face.
    extra: [usize; 2],
    canvases: usize,
    ms: [f64; 2],
}

/// The size the worker's working picture has for an original of this long edge (`apps/worker/src/faces_small.rs`: the largest reduction of 1, 1/2, 1/4, 1/8
/// that has at most 4096 px on the long edge and 12.6 MP).
fn working_edge(long: u32) -> u32 {
    (0..4)
        .map(|n| long.div_ceil(1 << n))
        .find(|e| *e <= 4096)
        .unwrap_or(4096)
}

fn frac(b: &[f32; 4], w: u32, h: u32) -> [f32; 4] {
    [b[0] / w as f32, b[1] / h as f32, b[2] / w as f32, b[3] / h as f32]
}

/// The small-face pass measured on synthetic originals: recall of faces that are 8 to 32 px in the preview, with and without the tiled pass, fingerprint
/// quality for each recognizer present, extra detections, time per photo. See the top of the file.
#[test]
#[ignore = "needs the models and the evaluation photos (see the top of this file)"]
fn small_faces() {
    let (Some(eval), models) = (
        std::env::var_os("FACES_EVAL_DIR").map(PathBuf::from),
        cyanotype_faces::model_dir(),
    ) else {
        eprintln!("FACES_EVAL_DIR is not set: skipped");
        return;
    };
    if !cyanotype_faces::models_installed(&models) {
        eprintln!("no models in {}: skipped", models.display());
        return;
    }
    let threads = std::env::var("FACES_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let cfg = EngineConfig {
        threads,
        ..EngineConfig::default()
    };
    // (name, engine, the recognizer's same-person threshold)
    let mut engines: Vec<(&str, Engine, f32)> = vec![(
        "SFace",
        Engine::load_with(
            &models.join("yunet.onnx"),
            &models.join("sface.onnx"),
            RecognizerSpec::SFACE,
            cfg,
        )
        .unwrap(),
        cyanotype_core::faces::SFACE.thresholds.same_face,
    )];
    for (name, file, thr) in [
        (
            "MobileFaceNet",
            "arcface_mbf_w600k.onnx",
            cyanotype_core::faces::ARCFACE_MBF.thresholds.same_face,
        ),
        (
            "ResNet-50",
            "arcface_r50_w600k.onnx",
            cyanotype_core::faces::ARCFACE_R50.thresholds.same_face,
        ),
    ] {
        if models.join(file).exists() {
            engines.push((
                name,
                Engine::load_with(
                    &models.join("yunet.onnx"),
                    &models.join(file),
                    RecognizerSpec::ARCFACE,
                    cfg,
                )
                .unwrap(),
                thr,
            ));
        }
    }
    let tcfg = TileConfig::default();
    let photos = load_photos_at(&eval, 2400);
    println!(
        "\n== 4. small faces: {} portraits (up to 2400 px), {threads} thread(s), tiles {} px with {} px overlap, new faces at score {}",
        photos.len(),
        tcfg.tile,
        tcfg.overlap,
        tcfg.new_face_score
    );
    // Sources: the face the detector finds at full size, sharp and confident, with its fingerprint under each recognizer.
    struct Src<'a> {
        photo: &'a Photo,
        det: Detection,
        emb: Vec<Vec<f32>>,
    }
    let mut sources: Vec<Src> = Vec::new();
    for p in &photos {
        let dets = engines[0].1.detector().detect(&p.rgb, p.w, p.h).unwrap();
        if let Some(d) = main_face(&dets).filter(|d| d.score >= 0.9) {
            let emb: Vec<Vec<f32>> = engines
                .iter()
                .map(|(_, e, _)| e.embed_face(&p.rgb, p.w, p.h, d).unwrap().unwrap())
                .collect();
            sources.push(Src { photo: p, det: *d, emb });
        }
    }
    let plain: Vec<Source> = sources
        .iter()
        .map(|s| Source {
            photo: s.photo,
            det: s.det,
            embedding: s.emb[0].clone(),
        })
        .collect();
    println!("{} source faces", sources.len());
    let sizes = [8.0f32, 10.0, 12.0, 16.0, 20.0, 24.0, 32.0];
    let per_cell = std::env::var("FACES_SMALL_CANVASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6usize);
    for (ow, oh) in [(6000u32, 4000u32), (4000, 3000), (8000, 6000)] {
        let long = ow.max(oh);
        let we = working_edge(long);
        let (ww, wh) = (
            (ow as f32 * we as f32 / long as f32).round() as u32,
            (oh as f32 * we as f32 / long as f32).round() as u32,
        );
        let pe = 1440u32;
        let (pw, ph) = (
            (ow as f32 * pe as f32 / long as f32).round() as u32,
            (oh as f32 * pe as f32 / long as f32).round() as u32,
        );
        let k = long as f32 / pe as f32;
        println!(
            "\n-- original {ow} x {oh} ({:.0} MP): preview {pw} x {ph}, working picture {ww} x {wh} ({:.1}x the preview), {} tiles",
            (ow as f64 * oh as f64) / 1e6,
            we as f32 / pe as f32,
            tiles::grid(ww, wh, &tcfg).len()
        );
        println!(
            "{:>7} {:>5} | {:>6} {:>6} | {:>6} {:>6} | usable A: {:>5} {:>5} {:>5} | usable A+B: {:>5} {:>5} {:>5} | {:>6} {:>6} | {:>6} {:>6}",
            "face px",
            "faces",
            "det A",
            "det AB",
            "fp A",
            "fp AB",
            "sface",
            "mbf",
            "r50",
            "sface",
            "mbf",
            "r50",
            "xtra A",
            "xtra B",
            "ms A",
            "ms B"
        );
        let mut total = SmallRow::default();
        for &size in &sizes {
            let on_canvas = size * k;
            let usable: Vec<usize> = (0..plain.len())
                .filter(|i| plain[*i].det.bbox[2].min(plain[*i].det.bbox[3]) >= on_canvas)
                .collect();
            let mut row = SmallRow::default();
            for (c, chunk) in usable.chunks(6).take(per_cell).enumerate() {
                let (px, pasted) = canvas_sized(
                    &plain,
                    chunk,
                    on_canvas,
                    ow,
                    oh,
                    7 + c as u64 + (size as u64) * 7919 + u64::from(ow),
                );
                row.canvases += 1;
                // The preview, as the worker stores it.
                let t = Instant::now();
                let prev = resize(&px, ow, oh, pw, ph);
                let stored = engines[0].1.analyse(&prev, pw, ph).unwrap();
                row.ms[0] += t.elapsed().as_secs_f64() * 1000.0;
                // The tiled pass over the working picture.
                let t = Instant::now();
                let work = if (ww, wh) == (ow, oh) {
                    None
                } else {
                    Some(resize(&px, ow, oh, ww, wh))
                };
                let wpx: &[u8] = work.as_deref().unwrap_or(&px);
                let dets = tiles::detect_tiled(engines[0].1.detector(), wpx, ww, wh, &tcfg).unwrap();
                let known: Vec<Known> = stored
                    .iter()
                    .map(|f| Known {
                        bbox: frac(&f.detection.bbox, pw, ph),
                        fingerprinted: f.embedding.is_some(),
                    })
                    .collect();
                let merge = tiles::plan_merge(&known, &dets, ww, wh, &tcfg);
                row.ms[1] += t.elapsed().as_secs_f64() * 1000.0;
                // The final faces: (box as fractions, where it is fingerprinted from: None, the preview or the working picture, detection).
                #[derive(Clone)]
                struct Fin {
                    b: [f32; 4],
                    from: Option<bool>, // Some(false) preview, Some(true) working picture
                    det: Detection,
                }
                let mut fin: Vec<Fin> = stored
                    .iter()
                    .map(|f| Fin {
                        b: frac(&f.detection.bbox, pw, ph),
                        from: f.embedding.is_some().then_some(false),
                        det: f.detection,
                    })
                    .collect();
                let a_only = fin.clone();
                for (i, d) in &merge.upgrades {
                    fin[*i] = Fin {
                        b: frac(&d.bbox, ww, wh),
                        from: Some(true),
                        det: *d,
                    };
                }
                for d in &merge.added {
                    fin.push(Fin {
                        b: frac(&d.bbox, ww, wh),
                        from: Some(true),
                        det: *d,
                    });
                }
                for (which, set) in [(0usize, &a_only), (1, &fin)] {
                    let mut used = vec![false; set.len()];
                    for p in &pasted {
                        let gt = frac(&p.gt, ow, oh);
                        if which == 0 {
                            row.faces += 1;
                        }
                        let best = set
                            .iter()
                            .enumerate()
                            .map(|(j, f)| (j, iou(&f.b, &gt)))
                            .filter(|(_, v)| *v >= 0.3)
                            .max_by(|a, b| a.1.total_cmp(&b.1));
                        let Some((j, _)) = best else { continue };
                        used[j] = true;
                        row.found[which] += 1;
                        let Some(from) = set[j].from else { continue };
                        row.fingerprinted[which] += 1;
                        let (img, iw, ih) = if from { (wpx, ww, wh) } else { (&prev[..], pw, ph) };
                        for (r, (_, e, thr)) in engines.iter().enumerate().take(3) {
                            let emb = e.embed_face(img, iw, ih, &set[j].det).unwrap();
                            if emb.is_some_and(|v| cosine(&v, &sources[p.source].emb[r]) >= *thr) {
                                row.usable[which][r] += 1;
                            }
                        }
                    }
                    row.extra[which] += used.iter().filter(|u| !**u).count();
                }
            }
            let n = row.faces.max(1) as f64;
            let pct = |v: usize| format!("{:.0}%", v as f64 * 100.0 / n);
            let cv = row.canvases.max(1) as f64;
            let engine_pct = |which: usize, r: usize| {
                if engines.len() > r {
                    pct(row.usable[which][r])
                } else {
                    "-".into()
                }
            };
            println!(
                "{:>7} {:>5} | {:>6} {:>6} | {:>6} {:>6} |         {:>5} {:>5} {:>5} |           {:>5} {:>5} {:>5} | {:>6.2} {:>6.2} | {:>6.0} {:>6.0}",
                size,
                row.faces,
                pct(row.found[0]),
                pct(row.found[1]),
                pct(row.fingerprinted[0]),
                pct(row.fingerprinted[1]),
                engine_pct(0, 0),
                engine_pct(0, 1),
                engine_pct(0, 2),
                engine_pct(1, 0),
                engine_pct(1, 1),
                engine_pct(1, 2),
                row.extra[0] as f64 / cv,
                row.extra[1] as f64 / cv,
                row.ms[0] / cv,
                row.ms[1] / cv
            );
            total.canvases += row.canvases;
            total.ms[0] += row.ms[0];
            total.ms[1] += row.ms[1];
            total.extra[0] += row.extra[0];
            total.extra[1] += row.extra[1];
        }
        let cv = total.canvases.max(1) as f64;
        println!(
            "  per canvas: preview pass {:.0} ms, tiled pass {:.0} ms; extra boxes (no pasted face there) A {:.2}, A+B {:.2}",
            total.ms[0] / cv,
            total.ms[1] / cv,
            total.extra[0] as f64 / cv,
            total.extra[1] as f64 / cv
        );
    }

    // Extra detections on real clutter: every portrait with its face painted over, as an original of 3000 and of 4000 px on the long edge (upscaled from
    // at most 2400, so smoother than a camera's pixels: this under-counts), searched by both passes. Whatever is found is a false detection or a bystander.
    println!(
        "\n-- false detections on the portraits with the main face painted over (any box is false, or an unnoticed bystander)"
    );
    for we in [3000u32, 4000] {
        let (mut prev_n, mut added_n, mut upgraded_n, mut photos_n, mut ms) = (0usize, 0usize, 0usize, 0usize, 0.0f64);
        let mut tiles_n = 0usize;
        for s in &sources {
            let p = s.photo;
            let mut rgb = p.rgb.clone();
            let b = s.det.bbox;
            let (x0, y0) = ((b[0] - b[2] * 0.3).max(0.0) as u32, (b[1] - b[3] * 0.3).max(0.0) as u32);
            let (x1, y1) = (
                ((b[0] + b[2] * 1.3) as u32).min(p.w),
                ((b[1] + b[3] * 1.3) as u32).min(p.h),
            );
            let mean = {
                let o = ((y0 * p.w) + x0) as usize * 3;
                [rgb[o], rgb[o + 1], rgb[o + 2]]
            };
            for y in y0..y1 {
                for x in x0..x1 {
                    let o = (y * p.w + x) as usize * 3;
                    rgb[o..o + 3].copy_from_slice(&mean);
                }
            }
            let long = p.w.max(p.h);
            let (w, h) = (
                (p.w as f32 * we as f32 / long as f32).round() as u32,
                (p.h as f32 * we as f32 / long as f32).round() as u32,
            );
            let (pw, ph) = (
                (p.w as f32 * 1440.0 / long as f32).round() as u32,
                (p.h as f32 * 1440.0 / long as f32).round() as u32,
            );
            let prev = resize(&rgb, p.w, p.h, pw, ph);
            let stored = engines[0].1.analyse(&prev, pw, ph).unwrap();
            prev_n += stored.len();
            let t = Instant::now();
            let work = resize(&rgb, p.w, p.h, w, h);
            let dets = tiles::detect_tiled(engines[0].1.detector(), &work, w, h, &tcfg).unwrap();
            let known: Vec<Known> = stored
                .iter()
                .map(|f| Known {
                    bbox: frac(&f.detection.bbox, pw, ph),
                    fingerprinted: f.embedding.is_some(),
                })
                .collect();
            let m = tiles::plan_merge(&known, &dets, w, h, &tcfg);
            ms += t.elapsed().as_secs_f64() * 1000.0;
            added_n += m.added.len();
            upgraded_n += m.upgrades.len();
            tiles_n += tiles::grid(w, h, &tcfg).len();
            photos_n += 1;
        }
        let n = photos_n.max(1) as f64;
        println!(
            "working picture {we} px: {photos_n} photos, preview pass {:.2} faces/photo, tiled pass adds {:.2} and fingerprints {:.2} more per photo ({:.0} ms, {:.1} tiles per photo)",
            prev_n as f64 / n,
            added_n as f64 / n,
            upgraded_n as f64 / n,
            ms / n,
            tiles_n as f64 / n
        );
    }
    println!("\nresident memory at the end: {} MB", rss_kb() / 1024);
}
