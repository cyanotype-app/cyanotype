//! Looking for small faces in a picture with more pixels than a preview, without ever feeding the detector more than one tile of it
//! (docs/faces.md, "Small faces, opt in"). The picture is cut into overlapping tiles of at most [`TileConfig::tile`] px, each goes through
//! the detector at its own size (no scaling: a tile is smaller than the detector's input edge), detections are moved back to the picture's
//! pixels, the ones cut by a tile's inner edge are dropped (the overlap guarantees that another tile holds the whole face) and the rest
//! are merged by non-maximum suppression. [`plan_merge`] then compares them with the faces the preview pass already stored.
use anyhow::Result;

use crate::yunet::{Detection, Detector, iou, nms};

/// How a picture is cut up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TileConfig {
    /// Edge of a tile, a multiple of 32 (the detector's padding). The detector's input tensor for it is `3 x tile x tile` floats.
    pub tile: u32,
    /// Pixels two neighbouring tiles share. A face no bigger than this is whole in at least one tile; bigger ones are in the preview pass.
    pub overlap: u32,
    /// A face needs at least this many pixels on its shorter side, in the picture searched, to be fingerprinted.
    pub min_face_px: f32,
    /// New faces need at least this detector score (the preview pass keeps 0.7; native pixels show more texture to be fooled by).
    pub new_face_score: f32,
    /// At most this many faces in a photo (the preview's and the new ones together).
    pub max_faces: usize,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self {
            tile: 960,
            overlap: 192,
            min_face_px: 32.0,
            new_face_score: 0.8,
            max_faces: 64,
        }
    }
}

/// A rectangle of the picture, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Starts of tiles along one axis: as many tiles of `tile` px as needed to cover `len`, `overlap` px shared, the last one pushed back to end at `len`.
fn starts(len: u32, tile: u32, overlap: u32) -> Vec<u32> {
    if len <= tile {
        return vec![0];
    }
    let step = (tile - overlap).max(1);
    let mut v: Vec<u32> = (0..).map(|i| i * step).take_while(|s| s + tile < len).collect();
    v.push(len - tile);
    v
}

/// The tiles of a `w` x `h` picture.
pub fn grid(w: u32, h: u32, cfg: &TileConfig) -> Vec<Rect> {
    let (xs, ys) = (starts(w, cfg.tile, cfg.overlap), starts(h, cfg.tile, cfg.overlap));
    let mut out = Vec::with_capacity(xs.len() * ys.len());
    for &y in &ys {
        for &x in &xs {
            out.push(Rect {
                x,
                y,
                w: cfg.tile.min(w),
                h: cfg.tile.min(h),
            });
        }
    }
    out
}

/// Bytes the search holds beyond the picture itself, for a tile of `tile` px: its copy (3 per pixel, RGB8), the detector's input (12, BGR f32) and the
/// runtime's activations, outputs and their copies (about 65 per pixel: a worker that has not run a tile yet grows by 66 to 70 MB for 960 x 960, `docs/faces.md`).
pub fn tile_bytes(tile: u32) -> u64 {
    let px = u64::from(tile) * u64::from(tile);
    px * (3 + 12 + 65)
}

/// Copy a tile of a `w`-wide RGB8 picture into `out` (resized to fit).
fn copy_tile(rgb: &[u8], w: u32, r: &Rect, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(r.w as usize * r.h as usize * 3);
    for y in r.y..r.y + r.h {
        let o = (y as usize * w as usize + r.x as usize) * 3;
        out.extend_from_slice(&rgb[o..o + r.w as usize * 3]);
    }
}

/// Faces of an RGB8 picture `w` x `h`, found tile by tile, in the picture's pixels, strongest first. Detections that a tile's inner edge cut are dropped.
pub fn detect_tiled(detector: &Detector, rgb: &[u8], w: u32, h: u32, cfg: &TileConfig) -> Result<Vec<Detection>> {
    anyhow::ensure!(
        rgb.len() == w as usize * h as usize * 3,
        "not a {w}x{h} RGB8 buffer ({} bytes)",
        rgb.len()
    );
    let mut all = Vec::new();
    let mut tile = Vec::new();
    for r in grid(w, h, cfg) {
        copy_tile(rgb, w, &r, &mut tile);
        for mut d in detector.detect(&tile, r.w, r.h)? {
            if cut_by_inner_edge(&d, &r, w, h) {
                continue;
            }
            let (dx, dy) = (r.x as f32, r.y as f32);
            d.bbox[0] += dx;
            d.bbox[1] += dy;
            for p in &mut d.landmarks {
                *p = [p[0] + dx, p[1] + dy];
            }
            all.push(d);
        }
    }
    Ok(nms(all, detector.config().nms_iou, cfg.max_faces))
}

/// Does the box touch a side of the tile that is not a side of the picture? Then the tile saw only part of the face.
fn cut_by_inner_edge(d: &Detection, r: &Rect, w: u32, h: u32) -> bool {
    const SLACK: f32 = 2.0;
    let [x, y, bw, bh] = d.bbox;
    (r.x > 0 && x <= SLACK)
        || (r.y > 0 && y <= SLACK)
        || (r.x + r.w < w && x + bw >= r.w as f32 - SLACK)
        || (r.y + r.h < h && y + bh >= r.h as f32 - SLACK)
}

/// A face the preview pass stored, as fractions of the photo.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Known {
    /// Left, top, width, height, as fractions.
    pub bbox: [f32; 4],
    /// It has a fingerprint already.
    pub fingerprinted: bool,
}

/// What the tiled search adds to what the preview pass found.
#[derive(Debug, Default, PartialEq)]
pub struct Merge {
    /// `(index into the known faces, its detection in the searched picture)`: a stored face without a fingerprint that the searched picture shows big enough.
    pub upgrades: Vec<(usize, Detection)>,
    /// Faces the preview pass did not find, big enough in the searched picture to be fingerprinted.
    pub added: Vec<Detection>,
}

/// Is `d` (pixels of a `w` x `h` picture) the face `k` already is? Overlapping boxes by IoU, or one mostly inside the other (a partial detection).
fn same_face(d: &Detection, k: &Known, w: u32, h: u32) -> bool {
    let (fw, fh) = (w as f32, h as f32);
    let kb = [k.bbox[0] * fw, k.bbox[1] * fh, k.bbox[2] * fw, k.bbox[3] * fh];
    if iou(&d.bbox, &kb) >= 0.3 {
        return true;
    }
    let iw = ((d.bbox[0] + d.bbox[2]).min(kb[0] + kb[2]) - d.bbox[0].max(kb[0])).max(0.0);
    let ih = ((d.bbox[1] + d.bbox[3]).min(kb[1] + kb[3]) - d.bbox[1].max(kb[1])).max(0.0);
    let smaller = (d.bbox[2] * d.bbox[3]).min(kb[2] * kb[3]);
    smaller > 0.0 && iw * ih / smaller >= 0.6
}

/// Compare the faces found in the searched picture (`w` x `h`) with the stored ones. A stored face is never replaced or removed: one with a fingerprint
/// is left as it is, one without gets the new detection (its person, rejections and cover stay with the row), and a face nobody had found is added
/// only when it is big enough to be fingerprinted and scores at least `cfg.new_face_score`.
pub fn plan_merge(known: &[Known], found: &[Detection], w: u32, h: u32, cfg: &TileConfig) -> Merge {
    let mut out = Merge::default();
    let mut room = cfg.max_faces.saturating_sub(known.len());
    let mut taken = vec![false; known.len()];
    for d in found {
        let big = d.min_side() >= cfg.min_face_px;
        let hit = known.iter().position(|k| same_face(d, k, w, h));
        match hit {
            Some(i) if known[i].fingerprinted || !big || taken[i] => {}
            Some(i) => {
                taken[i] = true;
                out.upgrades.push((i, *d));
            }
            None if big && d.score >= cfg.new_face_score && room > 0 => {
                room -= 1;
                out.added.push(*d);
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn det(score: f32, x: f32, y: f32, s: f32) -> Detection {
        Detection {
            score,
            bbox: [x, y, s, s],
            landmarks: [[x + s / 2.0, y + s / 2.0]; 5],
        }
    }

    #[test]
    fn tiles_cover_the_picture_with_the_overlap_and_never_exceed_the_tile() {
        let cfg = TileConfig::default();
        let (w, h) = (4000, 3000);
        let g = grid(w, h, &cfg);
        assert!(
            g.iter()
                .all(|r| r.w <= 960 && r.h <= 960 && r.x + r.w <= w && r.y + r.h <= h)
        );
        // Every pixel is in a tile; every column of pixels near a seam is in two tiles for at least `overlap` px.
        let xs = starts(w, 960, 192);
        assert_eq!(xs.first(), Some(&0));
        assert_eq!(xs.last(), Some(&(w - 960)));
        for pair in xs.windows(2) {
            assert!(pair[0] + 960 >= pair[1] + 192, "{pair:?}");
        }
        assert_eq!(g.len(), xs.len() * starts(h, 960, 192).len());
        // A picture smaller than a tile is one tile, its own size.
        assert_eq!(
            grid(500, 300, &cfg),
            vec![Rect {
                x: 0,
                y: 0,
                w: 500,
                h: 300
            }]
        );
        assert_eq!(grid(960, 960, &cfg).len(), 1);
    }

    #[test]
    fn a_face_up_to_the_overlap_is_whole_in_some_tile() {
        let cfg = TileConfig::default();
        let g = grid(4000, 3000, &cfg);
        for fx in (0..3800).step_by(37) {
            let (fx, fy, s) = (fx as f32, 1234.0, 190.0);
            assert!(
                g.iter().any(|r| fx >= r.x as f32
                    && fx + s <= (r.x + r.w) as f32
                    && fy >= r.y as f32
                    && fy + s <= (r.y + r.h) as f32),
                "face at {fx} is in no tile"
            );
        }
    }

    #[test]
    fn a_box_touching_an_inner_edge_is_cut_but_one_on_the_pictures_own_edge_is_not() {
        let r = Rect {
            x: 960,
            y: 0,
            w: 960,
            h: 960,
        };
        let (w, h) = (4000, 3000);
        assert!(
            cut_by_inner_edge(&det(0.9, 0.0, 100.0, 60.0), &r, w, h),
            "left edge is inner"
        );
        assert!(
            cut_by_inner_edge(&det(0.9, 900.0, 100.0, 60.0), &r, w, h),
            "right edge is inner"
        );
        assert!(
            !cut_by_inner_edge(&det(0.9, 400.0, 0.0, 60.0), &r, w, h),
            "top is the picture's"
        );
        assert!(
            cut_by_inner_edge(&det(0.9, 400.0, 900.0, 60.0), &r, w, h),
            "bottom is inner"
        );
        assert!(!cut_by_inner_edge(&det(0.9, 400.0, 400.0, 60.0), &r, w, h));
    }

    #[test]
    fn merge_adds_new_faces_upgrades_unfingerprinted_ones_and_leaves_the_rest() {
        let cfg = TileConfig::default();
        let (w, h) = (3000u32, 2000u32);
        let at = |x: f32, y: f32, s: f32| [x / w as f32, y / h as f32, s / w as f32, s / h as f32];
        let known = [
            Known {
                bbox: at(100.0, 100.0, 80.0),
                fingerprinted: true,
            },
            Known {
                bbox: at(1000.0, 500.0, 40.0),
                fingerprinted: false,
            },
            Known {
                bbox: at(2000.0, 900.0, 20.0),
                fingerprinted: false,
            },
        ];
        let found = [
            det(0.95, 102.0, 98.0, 80.0),    // the first again: left alone
            det(0.9, 1004.0, 502.0, 44.0),   // the second, now with enough pixels: upgrade
            det(0.9, 2002.0, 902.0, 24.0),   // the third, still under 32 px: left without a fingerprint
            det(0.85, 2500.0, 1500.0, 40.0), // new
            det(0.75, 500.0, 1500.0, 40.0),  // new but weak
            det(0.95, 700.0, 1700.0, 30.0),  // new but too small to fingerprint
        ];
        let m = plan_merge(&known, &found, w, h, &cfg);
        assert_eq!(m.upgrades.len(), 1);
        assert_eq!(m.upgrades[0].0, 1);
        assert_eq!(m.added, vec![found[3]]);
    }

    #[test]
    fn a_partial_detection_inside_a_known_face_is_not_a_new_face_and_the_cap_holds() {
        let cfg = TileConfig {
            max_faces: 2,
            ..TileConfig::default()
        };
        let (w, h) = (3000u32, 2000u32);
        let known = [Known {
            bbox: [100.0 / w as f32, 100.0 / h as f32, 400.0 / w as f32, 400.0 / h as f32],
            fingerprinted: true,
        }];
        // A 100 px box inside the 400 px face: IoU is low but it is mostly inside.
        let inside = det(0.95, 200.0, 200.0, 100.0);
        let a = det(0.95, 1500.0, 1000.0, 50.0);
        let b = det(0.9, 2500.0, 1000.0, 50.0);
        let m = plan_merge(&known, &[inside, a, b], w, h, &cfg);
        assert_eq!(m.added, vec![a], "one room left, the partial one is no face");
    }
}
