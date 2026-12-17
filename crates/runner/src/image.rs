//! The image config properties of the drop-in contract (chapter 17), read with the docker CLI.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use crate::docker::{self, DockerError};

/// The properties of an image config that users depend on when they switch images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageConfig {
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub user: String,
    pub working_dir: String,
    pub volumes: Vec<String>,
    pub exposed_ports: Vec<String>,
}

/// An image config for one platform.
#[derive(Debug, Clone)]
pub struct PlatformImage {
    /// The platform the image was built for, such as `linux/amd64`.
    pub platform: String,
    pub config: ImageConfig,
}

/// One property in which two image configs differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    pub property: &'static str,
    pub reference: String,
    pub candidate: String,
}

/// An image cannot be read for a platform.
#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("docker image inspect {image} printed an unexpected document: {source}")]
    Parse {
        image: String,
        source: serde_json::Error,
    },
    #[error("{image} has no {platform} image: the local image is {found}")]
    MissingPlatform {
        image: String,
        platform: String,
        found: String,
    },
}

/// Whether the local image `image` carries the label `key=value`; false when there is no such
/// local image.
pub async fn has_label(image: &str, key: &str, value: &str) -> Result<bool, DockerError> {
    let format = format!("{{{{ index .Config.Labels {key:?} }}}}");
    let output = docker::run_unchecked(
        &["image", "inspect", "--format", &format, image],
        None,
        docker::DEFAULT_TIMEOUT,
    )
    .await?;
    Ok(output.status == Some(0) && output.stdout.trim() == value)
}

/// Pulls `image` for `platform` and reads its config. An image that cannot be pulled, such as a
/// local build, is read from the local store, which must hold that platform.
pub async fn inspect(image: &str, platform: &str) -> Result<PlatformImage, InspectError> {
    let pulled = docker::run_unchecked(
        &["pull", "--quiet", "--platform", platform, image],
        None,
        PULL_TIMEOUT,
    )
    .await?;
    if pulled.status != Some(0) {
        tracing::info!(image, platform, stderr = %pulled.stderr.trim(), "pull failed, using the local image");
    }
    let json = docker::run(&["image", "inspect", "--format", "{{json .}}", image]).await?;
    let inspected: Inspected =
        serde_json::from_str(&json).map_err(|source| InspectError::Parse {
            image: image.to_owned(),
            source,
        })?;
    let found = inspected.platform();
    if found != platform {
        return Err(InspectError::MissingPlatform {
            image: image.to_owned(),
            platform: platform.to_owned(),
            found,
        });
    }
    Ok(PlatformImage {
        platform: found,
        config: inspected.config.into(),
    })
}

/// The properties in which `candidate` differs from `reference`.
pub fn differences(reference: &ImageConfig, candidate: &ImageConfig) -> Vec<Difference> {
    let pairs = [
        (
            "Entrypoint",
            show(&reference.entrypoint),
            show(&candidate.entrypoint),
        ),
        ("Cmd", show(&reference.cmd), show(&candidate.cmd)),
        (
            "User",
            format!("{:?}", reference.user),
            format!("{:?}", candidate.user),
        ),
        (
            "WorkingDir",
            format!("{:?}", reference.working_dir),
            format!("{:?}", candidate.working_dir),
        ),
        (
            "Volumes",
            format!("{:?}", reference.volumes),
            format!("{:?}", candidate.volumes),
        ),
        (
            "ExposedPorts",
            format!("{:?}", reference.exposed_ports),
            format!("{:?}", candidate.exposed_ports),
        ),
    ];
    pairs
        .into_iter()
        .filter(|(_, r, c)| r != c)
        .map(|(property, reference, candidate)| Difference {
            property,
            reference,
            candidate,
        })
        .collect()
}

const PULL_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Inspected {
    os: String,
    architecture: String,
    variant: Option<String>,
    config: RawConfig,
}

impl Inspected {
    fn platform(&self) -> String {
        match &self.variant {
            // arm64 images often carry the variant v8, which platform strings leave out.
            Some(v) if !(self.architecture == "arm64" && v == "v8") => {
                format!("{}/{}/{v}", self.os, self.architecture)
            }
            Some(_) | None => format!("{}/{}", self.os, self.architecture),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawConfig {
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    #[serde(default)]
    user: String,
    #[serde(default)]
    working_dir: String,
    volumes: Option<BTreeMap<String, serde_json::Value>>,
    exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
}

impl From<RawConfig> for ImageConfig {
    fn from(raw: RawConfig) -> Self {
        Self {
            entrypoint: raw.entrypoint,
            cmd: raw.cmd,
            user: raw.user,
            working_dir: raw.working_dir,
            volumes: raw.volumes.unwrap_or_default().into_keys().collect(),
            exposed_ports: raw.exposed_ports.unwrap_or_default().into_keys().collect(),
        }
    }
}

fn show(args: &Option<Vec<String>>) -> String {
    args.as_ref()
        .map_or_else(|| "none".to_owned(), |a| format!("{a:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFICIAL: &str = r#"{"Os":"linux","Architecture":"amd64","Config":{"User":"","Env":["PATH=/usr/bin"],"Entrypoint":["sh","-c","/mongot-on-prem/mongot --config /mongot-on-prem/config.default.yml"],"Cmd":null,"WorkingDir":"","Volumes":null,"ExposedPorts":null}}"#;

    #[test]
    fn reads_the_contract_properties_of_an_inspect_document() {
        let inspected: Inspected = serde_json::from_str(OFFICIAL).unwrap();
        assert_eq!(inspected.platform(), "linux/amd64");
        let config = ImageConfig::from(inspected.config);
        assert_eq!(
            config,
            ImageConfig {
                entrypoint: Some(vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "/mongot-on-prem/mongot --config /mongot-on-prem/config.default.yml".to_owned()
                ]),
                cmd: None,
                user: String::new(),
                working_dir: String::new(),
                volumes: Vec::new(),
                exposed_ports: Vec::new(),
            }
        );
    }

    #[test]
    fn names_arm64_without_the_v8_variant() {
        let inspected: Inspected = serde_json::from_str(
            r#"{"Os":"linux","Architecture":"arm64","Variant":"v8","Config":{}}"#,
        )
        .unwrap();
        assert_eq!(inspected.platform(), "linux/arm64");
    }

    #[test]
    fn reports_each_differing_property() {
        let reference =
            ImageConfig::from(serde_json::from_str::<Inspected>(OFFICIAL).unwrap().config);
        let candidate = ImageConfig {
            user: "mongot".to_owned(),
            exposed_ports: vec!["8080/tcp".to_owned()],
            ..reference.clone()
        };
        let found = differences(&reference, &candidate);
        let properties: Vec<_> = found.iter().map(|d| d.property).collect();
        assert_eq!(properties, ["User", "ExposedPorts"]);
        assert!(differences(&reference, &reference).is_empty());
    }
}
