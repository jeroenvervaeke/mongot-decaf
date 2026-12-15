//! `conformance/reference.yaml`: the images the suite runs against.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

/// The pinned reference images.
#[derive(Debug, Clone, Deserialize)]
pub struct Reference {
    pub mongot: MongotReference,
    pub mongod: MongodReference,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MongotReference {
    pub commit: String,
    pub official_image: OfficialImage,
    pub patched_image: PatchedImage,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OfficialImage {
    pub name: String,
    /// Digest by platform, such as `linux/amd64`.
    pub digests: BTreeMap<String, String>,
}

/// The official image with `patches/test-overrides.patch` applied, built by `build-reference`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchedImage {
    /// `key=value`, carried by every image that accepts `--internalTestOverrides`.
    pub label: String,
    /// `--embed_label` of the build, so the jar reports the official version.
    pub build_label: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MongodReference {
    pub image: String,
    pub versions: Vec<String>,
    /// Digest by version.
    pub digests: BTreeMap<String, String>,
}

/// `reference.yaml` cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum ReferenceError {
    #[error("cannot read {0}: {1}")]
    Read(String, std::io::Error),
    #[error("cannot parse {0}: {1}")]
    Parse(String, serde_norway::Error),
    #[error("reference.yaml has no {what} for {key}")]
    Missing { what: &'static str, key: String },
    #[error("patchedImage.label {0:?} is not key=value")]
    Label(String),
}

impl Reference {
    pub fn load(path: &Path) -> Result<Self, ReferenceError> {
        let shown = path.display().to_string();
        let text =
            std::fs::read_to_string(path).map_err(|e| ReferenceError::Read(shown.clone(), e))?;
        serde_norway::from_str(&text).map_err(|e| ReferenceError::Parse(shown, e))
    }

    /// The official mongot image pinned by digest for a platform.
    pub fn official_mongot(&self, platform: &str) -> Result<String, ReferenceError> {
        let image = &self.mongot.official_image;
        let digest = image
            .digests
            .get(platform)
            .ok_or_else(|| ReferenceError::Missing {
                what: "mongot digest",
                key: platform.to_owned(),
            })?;
        Ok(format!("{}@{digest}", image.name))
    }

    /// The local tag `build-reference` gives the patched image.
    pub fn patched_mongot(&self) -> String {
        let commit = &self.mongot.commit;
        let short = commit.get(..12).unwrap_or(commit);
        format!("mongot-conformance/test-overrides:{short}")
    }

    /// The patched image's label as key and value.
    pub fn overrides_label(&self) -> Result<(&str, &str), ReferenceError> {
        let label = &self.mongot.patched_image.label;
        label
            .split_once('=')
            .ok_or_else(|| ReferenceError::Label(label.clone()))
    }

    /// The mongod image of a version, pinned by digest.
    pub fn mongod(&self, version: &str) -> Result<String, ReferenceError> {
        let digest = self
            .mongod
            .digests
            .get(version)
            .ok_or_else(|| ReferenceError::Missing {
                what: "mongod digest",
                key: version.to_owned(),
            })?;
        Ok(format!("{}@{digest}", self.mongod.image))
    }
}
