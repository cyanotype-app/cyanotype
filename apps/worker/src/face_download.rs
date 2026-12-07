//! The opt-in face recognizers are InsightFace weights (non-commercial research licence, docs/faces.md), so they are never in the repo or in
//! an image: the worker downloads the one `FACES_RECOGNIZER` names the first time the faces job needs it, checks it against a sha256 pinned
//! here, and keeps it in `FACES_DOWNLOAD_DIR` (a volume, so it survives a redeploy). The source is Immich's mirror of the same
//! `w600k_*` ONNX files the InsightFace v0.7 release zips hold (`recognition/model.onnx` of `buffalo_s` and `buffalo_l`; the sha256
//! of each is the one of the file in the zip, measured on the evaluation set), pinned to a Hugging Face commit.
//!
//! A file that is there and hashes right is reused (hashed once per process; a half-written or tampered file is never loaded). The download
//! goes to a temporary name in the same directory, is hashed as it arrives, and is renamed into place only when length and sha256 match.
//! Any failure is an error for the caller to log and retry later; nothing here panics or leaves a partial file under the real name.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use cyanotype_core::faces::Model;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// Where downloaded weights are kept: `FACES_DOWNLOAD_DIR`, else `/var/lib/cyanotype/models/faces` (a named volume in the compose files).
pub fn download_dir() -> PathBuf {
    std::env::var_os("FACES_DOWNLOAD_DIR")
        .map_or_else(|| PathBuf::from("/var/lib/cyanotype/models/faces"), PathBuf::from)
}

/// One file: where it is, what it hashes to, how long it is.
#[derive(Clone, Copy, Debug)]
pub struct Pin {
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// `huggingface.co/immich-app/buffalo_s` at 0ff1751885575e62e084dff70549ce24a11fa5dc (2025-03-15): `w600k_mbf.onnx`.
pub const MBF: Pin = Pin {
    url: "https://huggingface.co/immich-app/buffalo_s/resolve/0ff1751885575e62e084dff70549ce24a11fa5dc/recognition/model.onnx",
    sha256: "9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f",
    bytes: 13_616_099,
};
/// `huggingface.co/immich-app/buffalo_l` at d09715916a0778919a770c343533641e250b8699 (2025-03-15): `w600k_r50.onnx`.
pub const R50: Pin = Pin {
    url: "https://huggingface.co/immich-app/buffalo_l/resolve/d09715916a0778919a770c343533641e250b8699/recognition/model.onnx",
    sha256: "4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43",
    bytes: 174_383_860,
};

/// The pinned download of an opt-in model; `None` for SFace, which is in the image.
pub fn pin(m: &Model) -> Option<Pin> {
    match m.setting {
        "arcface-mbf" => Some(MBF),
        "arcface-r50" => Some(R50),
        _ => None,
    }
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// sha256 of a file, read in chunks off the async threads.
async fn sha256_of(path: &Path) -> Result<(String, u64)> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut f = std::fs::File::open(&path)?;
        let (mut h, mut buf, mut n) = (Sha256::new(), vec![0u8; 1 << 20], 0u64);
        loop {
            let r = f.read(&mut buf)?;
            if r == 0 {
                break;
            }
            h.update(&buf[..r]);
            n += r as u64;
        }
        anyhow::Ok((hex(&h.finalize()), n))
    })
    .await
    .context("hash task panicked")?
}

/// Make sure `dest` holds the file `pin` describes, downloading it when it is missing or wrong. Returns once `dest` is verified.
pub async fn ensure(pin: &Pin, dest: &Path) -> Result<()> {
    if dest.exists() {
        match sha256_of(dest).await {
            Ok((sum, n)) if sum == pin.sha256 && n == pin.bytes => return Ok(()),
            Ok((sum, n)) => {
                tracing::warn!(file = %dest.display(), sha256 = sum, bytes = n, "downloaded face model does not match its pin: downloading it again")
            }
            Err(e) => {
                tracing::warn!(file = %dest.display(), error = %format!("{e:#}"), "could not read the downloaded face model: downloading it again")
            }
        }
    }
    let dir = dest.parent().context("download path has no directory")?;
    tokio::fs::create_dir_all(dir).await.with_context(|| {
        format!(
            "cannot create {} (FACES_DOWNLOAD_DIR must be a writable, persistent directory)",
            dir.display()
        )
    })?;
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("model");
    // Process id in the name: two workers (or a restart over a leftover) never write the same temporary file.
    let tmp = dir.join(format!(".{name}.{}.part", std::process::id()));
    let result = download(pin, &tmp).await;
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }
    tokio::fs::rename(&tmp, dest)
        .await
        .with_context(|| format!("move the downloaded model to {}", dest.display()))?;
    Ok(())
}

async fn download(pin: &Pin, tmp: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent("cyanotype-worker")
        .connect_timeout(Duration::from_secs(20))
        // A slow link must still finish 175 MB: the limit is for a stalled connection, not for the whole file.
        .read_timeout(Duration::from_secs(60))
        .timeout(Duration::from_secs(3600))
        .build()
        .context("http client")?;
    tracing::info!(url = pin.url, bytes = pin.bytes, "downloading a face model");
    let mut resp = client
        .get(pin.url)
        .send()
        .await
        .with_context(|| format!("download {}", pin.url))?
        .error_for_status()
        .with_context(|| format!("download {}", pin.url))?;
    let mut file = tokio::fs::File::create(tmp)
        .await
        .with_context(|| format!("create {}", tmp.display()))?;
    let (mut hash, mut got) = (Sha256::new(), 0u64);
    while let Some(chunk) = resp.chunk().await.with_context(|| format!("download {}", pin.url))? {
        got += chunk.len() as u64;
        if got > pin.bytes {
            bail!(
                "{} is longer than the {} bytes pinned: not the file we expect",
                pin.url,
                pin.bytes
            );
        }
        hash.update(&chunk);
        file.write_all(&chunk).await.context("write the downloaded model")?;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    let sum = hex(&hash.finalize());
    if got != pin.bytes || sum != pin.sha256 {
        bail!(
            "{} has sha256 {sum} ({got} bytes), expected {} ({} bytes): discarded",
            pin.url,
            pin.sha256,
            pin.bytes
        );
    }
    tracing::info!(url = pin.url, "face model downloaded and verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::{io::AsyncReadExt, net::TcpListener};

    use super::*;

    /// A one-route HTTP server: answers every request with `status` and `body`, and counts them.
    async fn serve(status: u16, body: Vec<u8>) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/m.onnx", l.local_addr().unwrap());
        let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = n.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { return };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = s.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        (url, n)
    }

    fn pin_of(url: &str, body: &[u8]) -> Pin {
        Pin {
            url: Box::leak(url.to_string().into_boxed_str()),
            sha256: Box::leak(hex(&Sha256::digest(body)).into_boxed_str()),
            bytes: body.len() as u64,
        }
    }

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!("cyanotype-face-dl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn the_pins_are_the_files_that_were_measured() {
        // The pins are for the weights the bake-off measured: sha256 of the InsightFace v0.7 release zips' `w600k_*.onnx`.
        assert_eq!(MBF.sha256.len(), 64);
        assert_eq!(R50.sha256.len(), 64);
        assert!(MBF.url.contains("/resolve/0ff1751885575e62e084dff70549ce24a11fa5dc/"));
        assert!(R50.url.contains("/resolve/d09715916a0778919a770c343533641e250b8699/"));
        use cyanotype_core::faces::{ARCFACE_MBF, ARCFACE_R50, SFACE};
        assert_eq!(pin(&ARCFACE_MBF).unwrap().bytes, MBF.bytes);
        assert_eq!(pin(&ARCFACE_R50).unwrap().bytes, R50.bytes);
        assert!(pin(&SFACE).is_none());
    }

    /// The real thing, over the network (14 MB from Hugging Face): the pinned URL still serves the pinned bytes. Not run by default.
    #[tokio::test]
    #[ignore = "downloads 14 MB from huggingface.co"]
    async fn the_pinned_mobilefacenet_url_serves_the_pinned_file() {
        let dir = scratch();
        let dest = dir.join("arcface-mbf.onnx");
        ensure(&MBF, &dest).await.unwrap();
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), MBF.bytes);
        // A second call finds it verified and does not download again (a deleted network would not matter): corrupt it and it is replaced.
        ensure(&MBF, &dest).await.unwrap();
        std::fs::write(&dest, b"truncated").unwrap();
        ensure(&MBF, &dest).await.unwrap();
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), MBF.bytes);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_download_is_verified_installed_and_then_reused() {
        let body: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let (url, hits) = serve(200, body.clone()).await;
        let dir = scratch();
        let dest = dir.join("arcface.onnx");
        let pin = pin_of(&url, &body);
        ensure(&pin, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(files(&dir), vec!["arcface.onnx"], "no temporary file is left");
        // A later start finds a verified file and does not ask again.
        ensure(&pin, &dest).await.unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_wrong_file_is_never_installed_and_a_wrong_file_in_place_is_replaced() {
        let body = vec![7u8; 5000];
        let (url, _) = serve(200, vec![8u8; 5000]).await;
        let dir = scratch();
        let dest = dir.join("m.onnx");
        let e = ensure(&pin_of(&url, &body), &dest).await.unwrap_err();
        assert!(format!("{e:#}").contains("discarded"), "{e:#}");
        assert!(files(&dir).is_empty(), "{:?}", files(&dir));
        // Too long, too short, an error status: all errors, nothing left behind.
        let (long, _) = serve(200, vec![7u8; 6000]).await;
        assert!(ensure(&pin_of(&long, &body), &dest).await.is_err());
        let (short, _) = serve(200, vec![7u8; 10]).await;
        assert!(ensure(&pin_of(&short, &body), &dest).await.is_err());
        let (broken, _) = serve(500, b"oops".to_vec()).await;
        assert!(ensure(&pin_of(&broken, &body), &dest).await.is_err());
        assert!(files(&dir).is_empty(), "{:?}", files(&dir));
        // A corrupt file already in place (an interrupted copy, a bit flip) is not trusted: it is fetched again.
        std::fs::write(&dest, b"garbage").unwrap();
        let (good, hits) = serve(200, body.clone()).await;
        ensure(&pin_of(&good, &body), &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_unreachable_server_and_an_unwritable_directory_are_errors_not_panics() {
        let body = vec![1u8; 100];
        let dir = scratch();
        // Nothing listens on this port any more.
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/m.onnx", l.local_addr().unwrap());
        drop(l);
        assert!(ensure(&pin_of(&url, &body), &dir.join("m.onnx")).await.is_err());
        // A directory that cannot be made (its parent is a file): the message names the setting.
        std::fs::write(dir.join("file"), b"x").unwrap();
        let e = ensure(&pin_of(&url, &body), &dir.join("file").join("sub").join("m.onnx"))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("FACES_DOWNLOAD_DIR"), "{e:#}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
