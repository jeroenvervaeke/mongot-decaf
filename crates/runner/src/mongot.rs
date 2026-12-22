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
    /// Extra `docker create` options, after the defaults, such as `--cpus 8` or a larger
    /// `--memory`.
    pub docker_args: Vec<String>,
    /// How the container ends when it is replaced or removed.
    pub ending: Ending,
}

/// How a mongot container ends when it is replaced or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ending {
    /// SIGKILL, the fastest.
    #[default]
    Kill,
    /// SIGTERM first, so shutdown hooks run, such as the coverage agent's that writes its data.
    Stop,
}

/// A mongot container and its volumes.
pub struct Mongot {
    spec: MongotSpec,
    data_volume: String,
    conf_volume: String,
    created: bool,
    ports: Option<Ports>,
    /// Files outside the volumes, copied into the container at every start, by path below `/`.
    root_files: Vec<ConformanceFile>,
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
            root_files: Vec::new(),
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

    /// The data volume as a tar archive, with paths relative to the data directory.
    pub async fn pack_data(&self) -> Result<Vec<u8>, DockerError> {
        let mount = format!("{}:{DATA_DIR}", self.data_volume);
        docker::run_bytes(
            &[
                "run",
                "--rm",
                "--label",
                &docker::owner_label(),
                "-v",
                &mount,
                "--entrypoint",
                "tar",
                &self.spec.helper_image,
                "-c",
                "-C",
                DATA_DIR,
                ".",
            ],
            Duration::from_secs(120),
        )
        .await
    }

    /// Empties the data volume and unpacks `archive`, made by [`Mongot::pack_data`], into it.
    pub async fn restore_data(&self, archive: &[u8]) -> Result<(), DockerError> {
        let mount = format!("{}:{DATA_DIR}", self.data_volume);
        let script = format!("find {DATA_DIR} -mindepth 1 -delete && tar -x -p -C {DATA_DIR}");
        let output = docker::run_unchecked(
            &[
                "run",
                "--rm",
                "--label",
                &docker::owner_label(),
                "-i",
                "-u",
                "0",
                "-v",
                &mount,
                "--entrypoint",
                "sh",
                &self.spec.helper_image,
                "-c",
                &script,
            ],
            Some(archive),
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

    /// Runs a shell command in a helper container that mounts both volumes, for file steps.
    pub async fn inspect_volumes(&self, script: &str) -> Result<docker::Output, DockerError> {
        let data = format!("{}:{DATA_DIR}", self.data_volume);
        let conf = format!("{}:{CONFORMANCE_DIR}", self.conf_volume);
        docker::run_unchecked(
            &[
                "run",
                "--rm",
                "--label",
                &docker::owner_label(),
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

    /// Keeps a file outside the volumes, such as `/data/plainfile`, for every later start. The
    /// container is created again at each start, so it cannot keep such a file itself.
    pub fn add_root_file(&mut self, file: ConformanceFile) {
        self.root_files.retain(|f| f.path != file.path);
        self.root_files.push(file);
    }

    /// Starts mongot in a new container with the current arguments and the root files.
    pub async fn start(&mut self) -> Result<Ports, DockerError> {
        self.start_without_ports().await?;
        self.read_ports().await
    }

    /// Starts the container without reading its published ports. A mongot that is expected to
    /// fail at startup can have exited already, and an exited container publishes no ports.
    pub async fn start_without_ports(&mut self) -> Result<(), DockerError> {
        if self.created {
            self.end().await?;
            docker::run(&["rm", "-f", &self.spec.name]).await?;
        }
        let mut args = self.container_args("create");
        args.extend([
            "--entrypoint".to_owned(),
            EXECUTABLE.to_owned(),
            self.spec.image.clone(),
        ]);
        args.extend(self.spec.args.iter().cloned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker::run(&args).await?;
        self.created = true;
        if !self.root_files.is_empty() {
            self.copy_in("/", &self.root_files).await?;
        }
        docker::run(&["start", &self.spec.name]).await?;
        Ok(())
    }

    /// Starts the image the way a user does: its own entrypoint, no arguments, and `config` at
    /// the default config path. The volumes are mounted as for [`Mongot::start`].
    pub async fn start_as_user(&mut self, config: &[u8]) -> Result<Ports, DockerError> {
        if self.created {
            self.end().await?;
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
        self.copy_in(DEFAULT_CONFIG_DIR, &[file]).await?;
        docker::run(&["start", &self.spec.name]).await?;
        self.read_ports().await
    }

    /// The text of a file of the container's own filesystem, such as a log file outside the
    /// volumes; `None` when there is no container or no such file.
    pub async fn read_root_file(&self, path: &str) -> Result<Option<String>, DockerError> {
        if !self.created {
            return Ok(None);
        }
        let source = format!("{}:{path}", self.spec.name);
        let output =
            docker::run_unchecked(&["cp", &source, "-"], None, Duration::from_secs(60)).await?;
        if output.status != Some(0) {
            return Ok(None);
        }
        let mut archive = tar::Archive::new(output.stdout.as_bytes());
        let Some(entry) = archive.entries()?.next() else {
            return Ok(None);
        };
        let mut text = String::new();
        std::io::Read::read_to_string(&mut entry?, &mut text)?;
        Ok(Some(text))
    }

    /// Copies files into the created container below `dir`.
    async fn copy_in(&self, dir: &str, files: &[ConformanceFile]) -> Result<(), DockerError> {
        let archive = tar_archive(files)?;
        let target = format!("{}:{dir}", self.spec.name);
        let copied = docker::run_unchecked(
            &["cp", "-", &target],
            Some(&archive),
            Duration::from_secs(60),
        )
        .await?;
        match copied.status {
            Some(0) => Ok(()),
            status => Err(DockerError::Failed {
                args: format!("cp - {target}"),
                status,
                stderr: copied.stderr,
            }),
        }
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
            "--memory",
            &crate::memory::docker_limit(crate::memory::MONGOT_MIB),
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
        args.extend(self.spec.docker_args.iter().cloned());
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

    /// Lets a container that is to be removed end the way its spec says.
    async fn end(&self) -> Result<(), DockerError> {
        match self.spec.ending {
            Ending::Kill => Ok(()),
            Ending::Stop => {
                let timeout = STOP_TIMEOUT_SECS.to_string();
                docker::run_unchecked(
                    &["stop", "-t", &timeout, &self.spec.name],
                    None,
                    Duration::from_secs(u64::from(STOP_TIMEOUT_SECS) + 30),
                )
                .await
                .map(drop)
            }
        }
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
        let memory = crate::memory::docker_limit(crate::memory::MONGOT_MIB);
        let mut argv = vec![
            "run",
            "--rm",
            "--label",
            &label,
            "--memory",
            &memory,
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
        if self.created {
            self.end().await?;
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
