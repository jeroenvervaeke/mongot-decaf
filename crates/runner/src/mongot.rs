//! Runs mongot from an image, the way the drop-in contract says users run it.

use std::time::Duration;

use crate::docker::{self, DockerError};

/// Where mongot finds the runner's files: config, password file, secrets.
pub const CONFORMANCE_DIR: &str = "/conformance";
/// The data directory volume.
pub const DATA_DIR: &str = "/data/mongot";
/// The executable inside the image.
pub const EXECUTABLE: &str = "/mongot-on-prem/mongot";
/// mongot's ports inside its container.
pub const GRPC_PORT: u16 = 27028;
pub const HEALTH_PORT: u16 = 8080;
pub const METRICS_PORT: u16 = 9946;
/// Where the official image's entrypoint reads its config: `DEFAULT_CONFIG_DIR/DEFAULT_CONFIG_NAME`.
pub const DEFAULT_CONFIG_DIR: &str = "/mongot-on-prem";
pub const DEFAULT_CONFIG_NAME: &str = "config.default.yml";
/// How long `stop` waits before docker sends SIGKILL.
const STOP_TIMEOUT_SECS: u32 = 30;

/// One file of the `/conformance` volume.
#[derive(Debug, Clone)]
pub struct ConformanceFile {
    /// Path relative to `/conformance`.
    pub path: String,
    pub content: Vec<u8>,
    pub mode: u32,
}

/// How to start one mongot container.
#[derive(Debug, Clone)]
pub struct MongotSpec {
    pub image: String,
    /// The image that writes volumes: any image with `sh` and `tar`.
    pub helper_image: String,
    pub name: String,
    pub network: String,
    /// `host:ip` entries for `--add-host`, so mongot reaches the in-process proxy and provider.
    pub hosts: Vec<(String, String)>,
    pub args: Vec<String>,
}

/// A mongot container and its volumes.
pub struct Mongot {
    spec: MongotSpec,
    data_volume: String,
    conf_volume: String,
    created: bool,
    ports: Option<Ports>,
}

/// The host ports mongot's container ports are published on.
#[derive(Debug, Clone, Copy)]
pub struct Ports {
    pub grpc: u16,
    pub health: u16,
    pub metrics: u16,
}

impl Mongot {
    /// Creates the two volumes of a mongot container. Nothing runs yet.
    pub async fn create(spec: MongotSpec) -> Result<Self, DockerError> {
        let data_volume = format!("{}-data", spec.name);
        let conf_volume = format!("{}-conf", spec.name);
        let label = docker::owner_label();
        docker::run(&["volume", "create", "--label", &label, &data_volume]).await?;
        docker::run(&["volume", "create", "--label", &label, &conf_volume]).await?;
        Ok(Self {
            spec,
            data_volume,
            conf_volume,
            created: false,
            ports: None,
        })
    }

    pub fn container(&self) -> &str {
        &self.spec.name
    }

    pub fn data_volume(&self) -> &str {
        &self.data_volume
    }

    /// The published ports of the running container.
    pub fn ports(&self) -> Option<Ports> {
        self.ports
    }

    /// Replaces the arguments for the next start.
    pub fn set_args(&mut self, args: Vec<String>) {
        self.spec.args = args;
    }

    /// Writes files into the `/conformance` volume, keeping their modes.
    pub async fn write_conformance_files(
        &self,
        files: &[ConformanceFile],
    ) -> Result<(), DockerError> {
        write_volume(
            &self.spec.helper_image,
            &self.conf_volume,
            CONFORMANCE_DIR,
            files,
        )
        .await
    }

    /// Writes files into the data volume.
    pub async fn write_data_files(&self, files: &[ConformanceFile]) -> Result<(), DockerError> {
        write_volume(&self.spec.helper_image, &self.data_volume, DATA_DIR, files).await
    }

    /// Runs a shell command in a helper container that mounts both volumes, for file steps.
    pub async fn inspect_volumes(&self, script: &str) -> Result<docker::Output, DockerError> {
        let data = format!("{}:{DATA_DIR}", self.data_volume);
        let conf = format!("{}:{CONFORMANCE_DIR}", self.conf_volume);
        docker::run_unchecked(
            &[
                "run",
                "--rm",
                "-v",
                &data,
                "-v",
                &conf,
                "--entrypoint",
                "sh",
                &self.spec.helper_image,
                "-c",
                script,
            ],
            None,
            Duration::from_secs(120),
        )
        .await
    }

    /// Starts mongot: creates the container on the first start, starts it again later.
    pub async fn start(&mut self) -> Result<Ports, DockerError> {
        if self.created {
            docker::run(&["rm", "-f", &self.spec.name]).await?;
        }
        let mut args = self.container_args("run");
        args.push("-d".to_owned());
        args.extend([
            "--entrypoint".to_owned(),
            EXECUTABLE.to_owned(),
            self.spec.image.clone(),
        ]);
        args.extend(self.spec.args.iter().cloned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker::run(&args).await?;
        self.created = true;
        self.read_ports().await
    }

    /// Starts the image the way a user does: its own entrypoint, no arguments, and `config` at
    /// the default config path. The volumes are mounted as for [`Mongot::start`].
    pub async fn start_as_user(&mut self, config: &[u8]) -> Result<Ports, DockerError> {
        if self.created {
            docker::run(&["rm", "-f", &self.spec.name]).await?;
        }
        let mut args = self.container_args("create");
        args.push(self.spec.image.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker::run(&args).await?;
        self.created = true;
        let file = ConformanceFile {
            path: DEFAULT_CONFIG_NAME.to_owned(),
            content: config.to_vec(),
            mode: 0o644,
        };
        let archive = tar_archive(&[file])?;
        let target = format!("{}:{DEFAULT_CONFIG_DIR}", self.spec.name);
        let copied = docker::run_unchecked(
            &["cp", "-", &target],
            Some(&archive),
            Duration::from_secs(60),
        )
        .await?;
        if copied.status != Some(0) {
            return Err(DockerError::Failed {
                args: format!("cp - {target}"),
                status: copied.status,
                stderr: copied.stderr,
            });
        }
        docker::run(&["start", &self.spec.name]).await?;
        self.read_ports().await
    }

    /// `docker <command>` with the name, network, volumes, published ports and hosts.
    fn container_args(&self, command: &str) -> Vec<String> {
        let label = docker::owner_label();
        let mut args: Vec<String> = [
            command,
            "--label",
            &label,
            "--name",
            &self.spec.name,
            "--network",
            &self.spec.network,
            "-v",
            &format!("{}:{DATA_DIR}", self.data_volume),
            "-v",
            &format!("{}:{CONFORMANCE_DIR}:ro", self.conf_volume),
            "-p",
            &format!("127.0.0.1::{GRPC_PORT}"),
            "-p",
            &format!("127.0.0.1::{HEALTH_PORT}"),
            "-p",
            &format!("127.0.0.1::{METRICS_PORT}"),
        ]
        .map(str::to_owned)
        .to_vec();
        for (host, ip) in &self.spec.hosts {
            args.push("--add-host".to_owned());
            args.push(format!("{host}:{ip}"));
        }
        args
    }

    async fn read_ports(&mut self) -> Result<Ports, DockerError> {
        let ports = Ports {
            grpc: docker::host_port(&self.spec.name, GRPC_PORT).await?,
            health: docker::host_port(&self.spec.name, HEALTH_PORT).await?,
            metrics: docker::host_port(&self.spec.name, METRICS_PORT).await?,
        };
        self.ports = Some(ports);
        Ok(ports)
    }

    /// SIGTERM, then SIGKILL after 30 s. Returns the exit code.
    pub async fn stop(&mut self) -> Result<i32, DockerError> {
        let timeout = STOP_TIMEOUT_SECS.to_string();
        docker::run(&["stop", "-t", &timeout, &self.spec.name]).await?;
        self.ports = None;
        docker::exit_code(&self.spec.name).await
    }

    /// SIGKILL.
    pub async fn kill(&mut self) -> Result<(), DockerError> {
        docker::run(&["kill", &self.spec.name]).await?;
        self.ports = None;
        Ok(())
    }

    /// Sends a signal without waiting.
    pub async fn signal(&self, signal: &str) -> Result<(), DockerError> {
        docker::run(&["kill", "--signal", signal, &self.spec.name])
            .await
            .map(drop)
    }

    pub async fn is_running(&self) -> Result<bool, DockerError> {
        if !self.created {
            return Ok(false);
        }
        docker::is_running(&self.spec.name).await
    }

    /// Waits until the container exits and returns its exit code, or `None` on timeout.
    pub async fn wait_exit(&mut self, timeout: Duration) -> Result<Option<i32>, DockerError> {
        let output = docker::run_unchecked(&["wait", &self.spec.name], None, timeout).await;
        match output {
            Ok(_) => {
                self.ports = None;
                docker::exit_code(&self.spec.name).await.map(Some)
            }
            Err(DockerError::Timeout { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Runs the image once with raw arguments, without config or volumes, and waits for it.
    pub async fn run_once(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<docker::Output, DockerError> {
        let label = docker::owner_label();
        let mut argv = vec![
            "run",
            "--rm",
            "--label",
            &label,
            "--entrypoint",
            EXECUTABLE,
            &self.spec.image,
        ];
        argv.extend(args.iter().map(String::as_str));
        docker::run_unchecked(&argv, None, timeout).await
    }

    /// stdout and stderr since the container was created.
    pub async fn logs(&self) -> Result<docker::Output, DockerError> {
        if !self.created {
            return Ok(docker::Output {
                status: None,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        docker::run_unchecked(&["logs", &self.spec.name], None, Duration::from_secs(60)).await
    }

    /// Removes what `cleanup` says: everything, the container only, or nothing.
    pub async fn remove(self, cleanup: Cleanup) -> Result<(), DockerError> {
        if cleanup == Cleanup::KeepAll {
            return Ok(());
        }
        docker::remove_containers(&[&self.spec.name]).await?;
        if cleanup == Cleanup::RemoveAll {
            docker::run_unchecked(
                &["volume", "rm", &self.data_volume, &self.conf_volume],
                None,
                Duration::from_secs(60),
            )
            .await?;
        }
        Ok(())
    }
}

/// What of a finished mongot stays for inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleanup {
    RemoveAll,
    KeepVolumes,
    /// The container keeps running with its volumes.
    KeepAll,
}

async fn write_volume(
    helper_image: &str,
    volume: &str,
    mount: &str,
    files: &[ConformanceFile],
) -> Result<(), DockerError> {
    let archive = tar_archive(files)?;
    let target = format!("{volume}:{mount}");
    let script = format!("tar -x -p -o -C {mount}");
    let label = docker::owner_label();
    let output = docker::run_unchecked(
        &[
            "run",
            "--rm",
            "--label",
            &label,
            "-i",
            "-u",
            "0",
            "-v",
            &target,
            "--entrypoint",
            "sh",
            helper_image,
            "-c",
            &script,
        ],
        Some(&archive),
        Duration::from_secs(120),
    )
    .await?;
    match output.status {
        Some(0) => Ok(()),
        status => Err(DockerError::Failed {
            args: format!("run helper {script}"),
            status,
            stderr: output.stderr,
        }),
    }
}

fn tar_archive(files: &[ConformanceFile]) -> Result<Vec<u8>, DockerError> {
    let mut builder = tar::Builder::new(Vec::new());
    for file in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(file.content.len()).map_err(std::io::Error::other)?);
        header.set_mode(file.mode);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        builder.append_data(&mut header, &file.path, file.content.as_slice())?;
    }
    Ok(builder.into_inner()?)
}
