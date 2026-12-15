//! A thin async wrapper over the `docker` CLI.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// How long a plain docker command may take. Image pulls and waits pass their own timeout.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// A docker command that failed.
#[derive(Debug, thiserror::Error)]
pub enum DockerError {
    #[error("cannot run docker: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("`docker {args}` timed out after {timeout:?}")]
    Timeout { args: String, timeout: Duration },
    #[error("`docker {args}` failed with exit code {status:?}: {stderr}")]
    Failed {
        args: String,
        status: Option<i32>,
        stderr: String,
    },
    #[error("unexpected output from `docker {args}`: {output}")]
    Output { args: String, output: String },
}

/// The output of a finished process.
#[derive(Debug, Clone)]
pub struct Output {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `docker args...` and returns its stdout, failing on a non-zero exit.
pub async fn run(args: &[&str]) -> Result<String, DockerError> {
    let output = run_unchecked(args, None, DEFAULT_TIMEOUT).await?;
    match output.status {
        Some(0) => Ok(output.stdout),
        _ => Err(DockerError::Failed {
            args: args.join(" "),
            status: output.status,
            stderr: output.stderr,
        }),
    }
}

/// Runs `docker args...` with optional stdin and returns its output whatever the exit code.
pub async fn run_unchecked(
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<Output, DockerError> {
    let mut command = Command::new("docker");
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input).await?;
        drop(pipe);
    }
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_elapsed| DockerError::Timeout {
            args: args.join(" "),
            timeout,
        })??;
    Ok(Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// The host port that a container's TCP port is published on.
pub async fn host_port(container: &str, port: u16) -> Result<u16, DockerError> {
    let spec = format!("{port}/tcp");
    let args = ["port", container, spec.as_str()];
    let out = run(&args).await?;
    out.lines()
        .find_map(|line| {
            line.rsplit_once(':')
                .and_then(|(_, p)| p.trim().parse().ok())
        })
        .ok_or_else(|| DockerError::Output {
            args: args.join(" "),
            output: out.clone(),
        })
}

/// Removes containers, ignoring ones that do not exist.
pub async fn remove_containers(names: &[&str]) -> Result<(), DockerError> {
    if names.is_empty() {
        return Ok(());
    }
    let mut args = vec!["rm", "-f", "-v"];
    args.extend_from_slice(names);
    run_unchecked(&args, None, DEFAULT_TIMEOUT).await.map(drop)
}

/// The gateway address of a docker network, which containers use to reach the host.
pub async fn network_gateway(network: &str) -> Result<String, DockerError> {
    let args = [
        "network",
        "inspect",
        network,
        "--format",
        "{{(index .IPAM.Config 0).Gateway}}",
    ];
    let out = run(&args).await?;
    let gateway = out.trim();
    if gateway.is_empty() {
        return Err(DockerError::Output {
            args: args.join(" "),
            output: out.clone(),
        });
    }
    Ok(gateway.to_owned())
}

/// The exit code of a stopped container.
pub async fn exit_code(container: &str) -> Result<i32, DockerError> {
    let args = ["inspect", container, "--format", "{{.State.ExitCode}}"];
    let out = run(&args).await?;
    out.trim().parse().map_err(|_nan| DockerError::Output {
        args: args.join(" "),
        output: out.clone(),
    })
}

/// Whether a container is running.
pub async fn is_running(container: &str) -> Result<bool, DockerError> {
    let args = ["inspect", container, "--format", "{{.State.Running}}"];
    Ok(run(&args).await?.trim() == "true")
}
