//! `models/manifest.toml`: which model files make up each release, pinned by
//! BLAKE3. Weights are not committed; the manifest is how a downloaded or
//! copied model is checked before use.
//!
//! The app finds newer releases in the same file as published
//! ([`sign`]: its Ed25519 signature on the first line, so a download is one
//! consistent object).

use std::path::{Path, PathBuf};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{Error, ModelMeta, Result};

/// Oldest model format this build can run (`format = 1` models lack
/// `resolution: "native"` and expect 720px-resized inputs).
pub const MIN_FORMAT: u32 = 2;

/// Newest model format this build can run: see [`ModelEntry::format`].
/// 3: `resolution: "pt2"` models (phone screenshots scaled, input shapes).
/// 4: oriented bounding boxes (6-channel box head, sidecar `obb: true`).
pub const FORMAT: u32 = 4;

/// Verifies the published manifest (hex Ed25519). The secret key signs it in
/// `models/publish.sh`.
pub const PUBLIC_KEY: &str = "2b435bc66679138ea76caebab594aa0e289782a47c431f0f08189ec6342a9ceb";

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(rename = "model", default)]
    pub models: Vec<ModelEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntry {
    pub name: String,
    pub version: String,
    /// `tiled` (fixed input, for mobile accelerators) or `dynamic` (CPU).
    pub variant: String,
    /// ONNX file name; its sidecar is `<file>.json`.
    pub file: String,
    pub blake3: String,
    /// The sidecar holds the classes and the calibration, so it is pinned too.
    pub sidecar_blake3: String,
    /// Directory URL the model and its sidecar are published under; empty
    /// until they are.
    #[serde(default)]
    pub url: String,
    /// Raised when a release needs a newer app or breaks input layout
    /// (missing labels, changed sidecar schema or preprocessing): apps keep
    /// entries in [`MIN_FORMAT`]..=[`FORMAT`].
    #[serde(default = "one")]
    pub format: u32,
}

fn err(p: &Path, e: impl std::fmt::Display) -> Error {
    Error::Meta(format!("{}: {e}", p.display()))
}

/// Hex BLAKE3 of a file or directory bundle (such as a compiled `.mlmodelc`).
///
/// Directories are hashed deterministically under a domain tag by sorting all
/// contained regular files by forward-slash UTF-8 relative path and feeding
/// `(rel_path, NUL, byte_len_le, bytes)` for each entry. Symlinks and special
/// files are rejected so tampered bundles cannot hide unhashed content.
pub fn blake3_file(p: &Path) -> Result<String> {
    if p.is_dir() {
        let mut files = Vec::new();
        collect_files(p, p, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut h = blake3::Hasher::new();
        h.update(b"unseen-dir-v1\0");
        for (rel, full) in files {
            let mut f = std::fs::File::open(&full).map_err(|e| err(&full, e))?;
            let len = f.metadata().map_err(|e| err(&full, e))?.len();
            h.update(rel.as_bytes());
            h.update(&[0]);
            h.update(&len.to_le_bytes());
            let copied = std::io::copy(&mut f, &mut h).map_err(|e| err(&full, e))?;
            if copied != len {
                return Err(Error::Meta(format!(
                    "{}: file size changed while hashing ({copied} != {len})",
                    full.display()
                )));
            }
        }
        return Ok(h.finalize().to_hex().to_string());
    }
    let f = std::fs::File::open(p).map_err(|e| err(p, e))?;
    let mut h = blake3::Hasher::new();
    h.update_reader(f).map_err(|e| err(p, e))?;
    Ok(h.finalize().to_hex().to_string())
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in std::fs::read_dir(dir).map_err(|e| err(dir, e))? {
        let entry = entry.map_err(|e| err(dir, e))?;
        let path = entry.path();
        let ty = entry.file_type().map_err(|e| err(&path, e))?;
        if ty.is_symlink() {
            return Err(Error::Meta(format!(
                "{}: symlinks are not allowed inside model bundles",
                path.display()
            )));
        }
        if ty.is_dir() {
            collect_files(root, &path, out)?;
        } else if ty.is_file() {
            let rel_path = path.strip_prefix(root).map_err(|e| err(&path, e))?;
            let mut parts = Vec::new();
            for c in rel_path.components() {
                let s = c
                    .as_os_str()
                    .to_str()
                    .ok_or_else(|| Error::Meta(format!("{}: non-UTF-8 path in model bundle", path.display())))?;
                parts.push(s);
            }
            out.push((parts.join("/"), path));
        } else {
            return Err(Error::Meta(format!(
                "{}: unsupported entry type inside model bundle",
                path.display()
            )));
        }
    }
    Ok(())
}

fn key<const N: usize>(what: &str, hex: &str) -> Result<[u8; N]> {
    let mut out = [0; N];
    hex::decode_to_slice(hex.trim(), &mut out).map_err(|e| Error::Meta(format!("{what}: {e}")))?;
    Ok(out)
}

/// `manifest` as published: its hex Ed25519 signature by the hex `secret`
/// key, a newline, then the manifest. Also returns the hex public key.
pub fn sign(manifest: &[u8], secret: &str) -> Result<(Vec<u8>, String)> {
    let k = SigningKey::from_bytes(&key("signing key", secret)?);
    let mut out = hex::encode(k.sign(manifest).to_bytes()).into_bytes();
    out.push(b'\n');
    out.extend_from_slice(manifest);
    Ok((out, hex::encode(k.verifying_key().to_bytes())))
}

impl Manifest {
    pub fn load(p: &Path) -> Result<Self> {
        let s = std::fs::read_to_string(p).map_err(|e| err(p, e))?;
        toml::from_str(&s).map_err(|e| err(p, e))
    }

    /// A downloaded manifest ([`sign`]'s output), accepted only if signed by
    /// `public_key` (hex; the app passes [`PUBLIC_KEY`]).
    pub fn signed(published: &[u8], public_key: &str) -> Result<Self> {
        let bad = |e: ed25519_dalek::SignatureError| Error::Meta(format!("manifest signature: {e}"));
        let split = published.iter().position(|&b| b == b'\n').unwrap_or(published.len());
        let (signature, manifest) = (&published[..split], published.get(split + 1..).unwrap_or_default());
        let signature = std::str::from_utf8(signature).map_err(|e| Error::Meta(format!("manifest signature: {e}")))?;
        VerifyingKey::from_bytes(&key("manifest key", public_key)?)
            .map_err(bad)?
            .verify(manifest, &Signature::from_bytes(&key("manifest signature", signature)?))
            .map_err(bad)?;
        let s = std::str::from_utf8(manifest).map_err(|e| Error::Meta(format!("manifest: {e}")))?;
        toml::from_str(s).map_err(|e| Error::Meta(format!("manifest: {e}")))
    }

    /// The newest published `variant` release this build can run, if it is
    /// newer than the model at `installed` (or `installed` uses an
    /// incompatible format). A model that is not a listed `variant` release is
    /// the user's own choice and is never replaced.
    pub fn update(&self, variant: &str, installed: Option<&Path>) -> Result<Option<&ModelEntry>> {
        let runnable = |f: u32| (MIN_FORMAT..=FORMAT).contains(&f);
        let current = match installed.map(|p| self.verify(p)) {
            Some(Ok(e)) if e.variant == variant && runnable(e.format) => Version::parse(&e.version).ok(),
            Some(Ok(e)) if e.variant == variant => None,
            Some(_) => return Ok(None),
            None => None,
        };
        let newest = self
            .models
            .iter()
            .filter(|m| m.variant == variant && !m.url.is_empty() && runnable(m.format))
            .filter_map(|m| Some((Version::parse(&m.version).ok()?, m)))
            .max_by(|a, b| a.0.cmp(&b.0));
        Ok(newest
            .filter(|(v, _)| current.as_ref().is_none_or(|c| v > c))
            .map(|(_, m)| m))
    }

    /// Checks a model and its sidecar against the manifest. Releases share
    /// file names across versions, so the model's hash picks the entry.
    pub fn verify(&self, model: &Path) -> Result<&ModelEntry> {
        let name = model.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let listed: Vec<&ModelEntry> = self.models.iter().filter(|m| m.file == name).collect();
        if listed.is_empty() {
            return Err(err(model, "not listed in the manifest"));
        }
        let got = blake3_file(model)?;
        let same: Vec<&&ModelEntry> = listed.iter().filter(|m| m.blake3 == got).collect();
        if same.is_empty() {
            let versions: Vec<&str> = listed.iter().map(|m| m.version.as_str()).collect();
            return Err(err(
                model,
                format!("blake3 {got} matches no listed version ({})", versions.join(", ")),
            ));
        }
        // Versions can share weights and differ only in calibration.
        let sidecar = ModelMeta::sidecar(model);
        let got = blake3_file(&sidecar)?;
        let e = same.iter().find(|m| m.sidecar_blake3 == got).ok_or_else(|| {
            let versions: Vec<&str> = same.iter().map(|m| m.version.as_str()).collect();
            err(
                &sidecar,
                format!(
                    "blake3 {got} matches the sidecar of no version with these weights ({})",
                    versions.join(", ")
                ),
            )
        })?;
        Ok(e)
    }
}

impl ModelEntry {
    /// An entry describing the files as they are now.
    pub fn describe(model: &Path, name: &str, version: &str, variant: &str) -> Result<Self> {
        Ok(Self {
            name: name.into(),
            version: version.into(),
            variant: variant.into(),
            file: model
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| err(model, "no file name"))?
                .into(),
            blake3: blake3_file(model)?,
            sidecar_blake3: blake3_file(&ModelMeta::sidecar(model))?,
            url: String::new(),
            format: FORMAT,
        })
    }

    /// Where the model is published.
    pub fn model_url(&self) -> String {
        format!("{}/{}", self.url.trim_end_matches('/'), self.file)
    }

    /// Where the sidecar is published.
    pub fn sidecar_url(&self) -> String {
        format!("{}.json", self.model_url())
    }

    /// As a `[[model]]` table to paste into the manifest.
    pub fn to_toml(&self) -> Result<String> {
        let m = Manifest {
            models: vec![self.clone()],
        };
        toml::to_string(&m).map_err(|e| Error::Meta(e.to_string()))
    }
}

/// Default manifest location relative to the repository root.
pub fn default_manifest() -> PathBuf {
    PathBuf::from("models/manifest.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_accepts_listed_files_and_rejects_changes() {
        let dir = std::env::temp_dir().join(format!("unseen-manifest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let model = dir.join("m.onnx");
        std::fs::write(&model, b"weights").unwrap();
        std::fs::write(ModelMeta::sidecar(&model), b"{}").unwrap();
        let entry = ModelEntry::describe(&model, "m", "1", "tiled").unwrap();
        let manifest: Manifest = toml::from_str(&entry.to_toml().unwrap()).unwrap();
        assert!(manifest.verify(&model).is_ok());
        // A recalibrated sidecar no longer matches.
        std::fs::write(ModelMeta::sidecar(&model), b"{\"calibration\":1}").unwrap();
        assert!(manifest.verify(&model).is_err());
        assert!(manifest.verify(&dir.join("other.onnx")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signed_manifest_offers_only_newer_runnable_releases() {
        let dir = std::env::temp_dir().join(format!("unseen-manifest-u-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let model = dir.join("m.onnx");
        let mut text = String::new();
        // 0.4.0 is too old (< MIN_FORMAT), 3.0.0 needs a newer app (> FORMAT), 0.9.0 is not published.
        for (v, url, format) in [
            ("0.4.0", "https://x/0", MIN_FORMAT - 1),
            ("1.0.0", "https://x/1", MIN_FORMAT),
            ("2.0.0", "https://x/2/", FORMAT),
            ("3.0.0", "https://x/3", FORMAT + 1),
            ("0.9.0", "", FORMAT),
        ] {
            std::fs::write(&model, v).unwrap();
            std::fs::write(ModelMeta::sidecar(&model), v).unwrap();
            let mut e = ModelEntry::describe(&model, "m", v, "tiled").unwrap();
            e.url = url.into();
            e.format = format;
            text += &e.to_toml().unwrap();
        }
        let secret = "11".repeat(32);
        let (published, public) = sign(text.as_bytes(), &secret).unwrap();
        let m = Manifest::signed(&published, &public).unwrap();
        assert!(Manifest::signed(&[&published[..], b" "].concat(), &public).is_err());
        assert!(Manifest::signed(&published, &"22".repeat(32)).is_err());
        assert!(Manifest::signed(text.as_bytes(), &public).is_err());

        // Manifests of only older formats offer nothing.
        let legacy_only = Manifest {
            models: m.models.iter().filter(|e| e.format < MIN_FORMAT).cloned().collect(),
        };
        assert!(legacy_only.update("tiled", None).unwrap().is_none());

        let newest = m.update("tiled", None).unwrap().unwrap();
        assert_eq!(
            (newest.version.as_str(), newest.model_url().as_str()),
            ("2.0.0", "https://x/2/m.onnx")
        );
        assert_eq!(newest.sidecar_url(), "https://x/2/m.onnx.json");
        assert!(m.update("dynamic", None).unwrap().is_none());
        // Installed 0.9.0 is unpublished/older; 0.4.0 (< MIN_FORMAT) and 3.0.0 (> FORMAT)
        // both use incompatible formats -> all offer 2.0.0; 2.0.0 is current;
        // unknown files are the user's.
        assert_eq!(m.update("tiled", Some(&model)).unwrap().unwrap().version, "2.0.0");
        for (content, offered) in [
            ("2.0.0", false),
            ("1.0.0", true),
            ("0.4.0", true),
            ("3.0.0", true),
            ("mine", false),
        ] {
            std::fs::write(&model, content).unwrap();
            std::fs::write(ModelMeta::sidecar(&model), content).unwrap();
            assert_eq!(m.update("tiled", Some(&model)).unwrap().is_some(), offered, "{content}");
        }
        // A release of another variant was imported on purpose.
        assert!(m.update("dynamic", Some(&model)).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_picks_the_version_by_hash() {
        let dir = std::env::temp_dir().join(format!("unseen-manifest-v-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let model = dir.join("m.onnx");
        let mut text = String::new();
        for (v, w) in [("1", "old"), ("2", "new")] {
            std::fs::write(&model, w).unwrap();
            std::fs::write(ModelMeta::sidecar(&model), v).unwrap();
            text += &ModelEntry::describe(&model, "m", v, "tiled")
                .unwrap()
                .to_toml()
                .unwrap();
        }
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert_eq!(manifest.verify(&model).unwrap().version, "2");
        std::fs::write(&model, "old").unwrap();
        std::fs::write(ModelMeta::sidecar(&model), "1").unwrap();
        assert_eq!(manifest.verify(&model).unwrap().version, "1");
        // Version 1 weights with version 2's sidecar.
        std::fs::write(ModelMeta::sidecar(&model), "2").unwrap();
        assert!(manifest.verify(&model).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_tells_recalibrations_of_one_model_apart() {
        let dir = std::env::temp_dir().join(format!("unseen-manifest-c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let model = dir.join("m.onnx");
        std::fs::write(&model, "weights").unwrap();
        let mut text = String::new();
        for v in ["1", "2"] {
            std::fs::write(ModelMeta::sidecar(&model), v).unwrap();
            text += &ModelEntry::describe(&model, "m", v, "tiled")
                .unwrap()
                .to_toml()
                .unwrap();
        }
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert_eq!(manifest.verify(&model).unwrap().version, "2");
        std::fs::write(ModelMeta::sidecar(&model), "1").unwrap();
        assert_eq!(manifest.verify(&model).unwrap().version, "1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blake3_file_hashes_directory_bundles_deterministically() {
        let base = std::env::temp_dir().join(format!("unseen-manifest-dir-{}", std::process::id()));
        let a = base.join("a.mlmodelc");
        let b = base.join("b.mlmodelc");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(a.join("weights")).unwrap();
        std::fs::create_dir_all(b.join("weights")).unwrap();
        // Write files in different orders to ensure sorting makes the hash deterministic.
        std::fs::write(a.join("model.mil"), "mil-text").unwrap();
        std::fs::write(a.join("weights/weight.bin"), [1u8, 2, 3, 4]).unwrap();
        std::fs::write(b.join("weights/weight.bin"), [1u8, 2, 3, 4]).unwrap();
        std::fs::write(b.join("model.mil"), "mil-text").unwrap();

        let ha = blake3_file(&a).unwrap();
        let hb = blake3_file(&b).unwrap();
        assert_eq!(ha, hb);

        std::fs::write(b.join("weights/weight.bin"), [1u8, 2, 3, 5]).unwrap();
        assert_ne!(ha, blake3_file(&b).unwrap());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
