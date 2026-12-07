//! Face recognition: an aligned 112 x 112 face goes in, a unit-length embedding comes out, and two faces are the same person when
//! the cosine of their embeddings is high. Two families of network, which differ only in what they are fed and what they are called:
//!
//!  * SFace (OpenCV zoo, `face_recognition_sface_2021dec.onnx`, Apache 2.0): a MobileFaceNet trained with the sigmoid-constrained
//!    hypersphere loss. RGB, 0..255, not normalised; input `data`, output `fc1`; 128 dimensions. The default.
//!  * ArcFace (InsightFace's `w600k_mbf` and `w600k_r50`, non-commercial research licence, opt-in and downloaded at run time):
//!    RGB, `(x - 127.5) / 127.5`; the session's first input and first output (the names differ between exports); 512 dimensions.
use std::{path::Path, sync::Mutex};

use anyhow::{Result, bail};
use ort::value::Tensor;

use crate::{align::SIZE, l2_normalize};

/// SFace's embedding length.
pub const DIM: usize = 128;

/// How a recognizer wants its crop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// Channel-first floats 0..255 (SFace).
    Raw255,
    /// Channel-first `(x - 127.5) / 127.5` (ArcFace).
    Signed,
}

/// What a caller knows of the network it loads: how to feed it and how long its answer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecognizerSpec {
    pub input: Input,
    pub dim: usize,
}

impl RecognizerSpec {
    pub const SFACE: Self = Self {
        input: Input::Raw255,
        dim: DIM,
    };
    pub const ARCFACE: Self = Self {
        input: Input::Signed,
        dim: 512,
    };
}

/// An aligned crop (112 x 112 RGB8) as the network's input: channel-first floats, scaled as `input` says.
pub fn preprocess_as(crop: &[u8], input: Input) -> Result<Vec<f32>> {
    if crop.len() != SIZE * SIZE * 3 {
        bail!("an aligned face is {SIZE}x{SIZE} RGB8, got {} bytes", crop.len());
    }
    let plane = SIZE * SIZE;
    let mut out = vec![0f32; 3 * plane];
    for i in 0..plane {
        for c in 0..3 {
            let v = f32::from(crop[i * 3 + c]);
            out[c * plane + i] = match input {
                Input::Raw255 => v,
                Input::Signed => (v - 127.5) / 127.5,
            };
        }
    }
    Ok(out)
}

/// [`preprocess_as`] for SFace.
pub fn preprocess(crop: &[u8]) -> Result<Vec<f32>> {
    preprocess_as(crop, Input::Raw255)
}

pub struct Recognizer {
    session: Mutex<ort::session::Session>,
    spec: RecognizerSpec,
    /// `None` for SFace, whose names are fixed (`data`, `fc1`); otherwise the session's first input and first output.
    names: Option<(String, String)>,
}

impl Recognizer {
    /// SFace.
    pub fn load(file: &Path, threads: usize) -> Result<Self> {
        Self::load_with(file, threads, RecognizerSpec::SFACE)
    }

    pub fn load_with(file: &Path, threads: usize, spec: RecognizerSpec) -> Result<Self> {
        let session = crate::session(file, threads)?;
        let names = match spec.input {
            Input::Raw255 => None,
            Input::Signed => {
                let (Some(i), Some(o)) = (session.inputs().first(), session.outputs().first()) else {
                    bail!("{} has no input or no output", file.display());
                };
                Some((i.name().to_string(), o.name().to_string()))
            }
        };
        Ok(Self {
            session: Mutex::new(session),
            spec,
            names,
        })
    }

    pub fn spec(&self) -> RecognizerSpec {
        self.spec
    }

    /// The unit-length embedding of an aligned 112 x 112 RGB8 face.
    pub fn embed(&self, crop: &[u8]) -> Result<Vec<f32>> {
        let data = preprocess_as(crop, self.spec.input)?;
        let input = Tensor::from_array(([1usize, 3, SIZE, SIZE], data.into_boxed_slice()))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let (in_name, out_name) = self
            .names
            .as_ref()
            .map_or(("data", "fc1"), |(i, o)| (i.as_str(), o.as_str()));
        let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let outputs = session
            .run(ort::inputs![in_name => input])
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let (shape, v) = outputs[out_name]
            .try_extract_tensor::<f32>()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if v.len() != self.spec.dim || shape.len() != 2 {
            bail!("unexpected face embedding shape {shape:?}");
        }
        let mut v = v.to_vec();
        l2_normalize(&mut v);
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crop_becomes_channel_first_floats_in_rgb_order() {
        let mut crop = vec![0u8; SIZE * SIZE * 3];
        crop[0..3].copy_from_slice(&[1, 2, 3]);
        crop[3..6].copy_from_slice(&[4, 5, 6]);
        let t = preprocess(&crop).unwrap();
        let plane = SIZE * SIZE;
        assert_eq!([t[0], t[1]], [1.0, 4.0]);
        assert_eq!([t[plane], t[plane + 1]], [2.0, 5.0]);
        assert_eq!([t[2 * plane], t[2 * plane + 1]], [3.0, 6.0]);
    }

    #[test]
    fn arcface_input_is_centred_and_scaled_and_sface_input_is_untouched() {
        let mut crop = vec![0u8; SIZE * SIZE * 3];
        crop[0..3].copy_from_slice(&[0, 255, 128]);
        let plane = SIZE * SIZE;
        let a = preprocess_as(&crop, Input::Signed).unwrap();
        assert_eq!([a[0], a[plane], a[2 * plane]], [-1.0, 1.0, 0.5 / 127.5]);
        // Same layout, only the scale differs; SFace's is byte-identical to what it always was.
        assert_eq!(preprocess_as(&crop, Input::Raw255).unwrap(), preprocess(&crop).unwrap());
        assert_eq!(preprocess(&crop).unwrap()[plane], 255.0);
    }

    #[test]
    fn a_crop_of_the_wrong_size_is_refused() {
        assert!(preprocess(&[0; 10]).is_err());
    }
}
