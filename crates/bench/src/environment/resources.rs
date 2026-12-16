//! Resource collection: a helper container reads mongot's cgroup every second (`anon` from
//! `memory.stat`, `memory.current`, CPU time) and the open file descriptors of its processes.

use std::process::Stdio;
use std::time::Duration;

use tokio::time::Instant;

use runner::docker::{self, DockerError};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use super::BenchEnv;
use crate::recorder::to_f64;

/// The sampling loop, in `sh`. `$D` is the container's cgroup under either docker cgroup driver.
const SCRIPT: &str = r#"D=/cg/system.slice/docker-$ID.scope; [ -d "$D" ] || D=/cg/docker/$ID
while [ -d "$D" ]; do
  a=$(grep '^anon ' $D/memory.stat | cut -d' ' -f2)
  c=$(cat $D/memory.current)
  u=$(grep '^usage_usec ' $D/cpu.stat | cut -d' ' -f2)
  f=$(for p in /proc/[0-9]*; do ls $p/fd 2>/dev/null | wc -l; done | sort -n | tail -1)
  echo "$a $c $u $f"
  sleep 1
done"#;

/// One sample.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ResourceSample {
    /// Milliseconds since the sampler started.
    pub at_ms: u64,
    pub anon_bytes: u64,
    pub current_bytes: u64,
    pub cpu_usec: u64,
    pub fds: u64,
}

/// What the report shows for a window of samples.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceSummary {
    pub peak_anon_bytes: u64,
    pub mean_anon_bytes: f64,
    pub peak_current_bytes: u64,
    pub cpu_seconds: f64,
    pub max_fds: u64,
    pub samples: usize,
}

/// A running sampler.
pub struct ResourceSampler {
    child: Child,
    reader: JoinHandle<Vec<ResourceSample>>,
}

#[derive(Debug, thiserror::Error)]
pub enum SamplerError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("cannot run the sampler: {0}")]
    Spawn(std::io::Error),
    #[error("the sampler has no output")]
    NoOutput,
    #[error("the sampler task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl BenchEnv {
    /// Starts sampling the container `name`. Sample times count from `origin`.
    pub async fn sample_resources(
        &self,
        name: &str,
        origin: Instant,
    ) -> Result<ResourceSampler, SamplerError> {
        let id = docker::run(&["inspect", "-f", "{{.Id}}", name]).await?;
        let label = docker::owner_label();
        let mut child = Command::new("docker")
            .args([
                "run",
                "--rm",
                "--label",
                &label,
                "--memory",
                "64m",
                "--pid",
                &format!("container:{name}"),
                "-v",
                "/sys/fs/cgroup:/cg:ro",
                "-e",
                &format!("ID={}", id.trim()),
                "--entrypoint",
                "sh",
                self.helper_image(),
                "-c",
                SCRIPT,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(SamplerError::Spawn)?;
        let stdout = child.stdout.take().ok_or(SamplerError::NoOutput)?;
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut samples = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(sample) = parse(&line, origin.elapsed()) {
                    samples.push(sample);
                }
            }
            samples
        });
        Ok(ResourceSampler { child, reader })
    }

    /// The bytes in mongot's data volume: the index size on disk.
    pub async fn data_size(&self, volume: &str) -> Result<u64, DockerError> {
        let mount = format!("{volume}:/d:ro");
        let label = docker::owner_label();
        let out = docker::run(&[
            "run",
            "--rm",
            "--label",
            &label,
            "--memory",
            "64m",
            "-v",
            &mount,
            "--entrypoint",
            "du",
            self.helper_image(),
            "-sb",
            "/d",
        ])
        .await?;
        out.split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| DockerError::Output {
                args: "du -sb".into(),
                output: out.clone(),
            })
    }
}

impl ResourceSampler {
    /// Stops sampling and returns every sample.
    pub async fn stop(mut self) -> Result<Vec<ResourceSample>, SamplerError> {
        if let Err(e) = self.child.kill().await {
            tracing::warn!(error = %e, "cannot stop the resource sampler");
        }
        Ok(self.reader.await?)
    }
}

/// Summarises the samples between `from` and `to` milliseconds.
pub fn summarize(samples: &[ResourceSample], from_ms: u64, to_ms: u64) -> Option<ResourceSummary> {
    let window: Vec<&ResourceSample> = samples
        .iter()
        .filter(|s| (from_ms..=to_ms).contains(&s.at_ms))
        .collect();
    let first = window.first()?;
    let last = window.last()?;
    let total: f64 = window.iter().map(|s| to_f64(s.anon_bytes)).sum();
    Some(ResourceSummary {
        peak_anon_bytes: window.iter().map(|s| s.anon_bytes).max()?,
        mean_anon_bytes: total / to_f64(u64::try_from(window.len()).ok()?),
        peak_current_bytes: window.iter().map(|s| s.current_bytes).max()?,
        cpu_seconds: to_f64(last.cpu_usec.saturating_sub(first.cpu_usec)) / 1e6,
        max_fds: window.iter().map(|s| s.fds).max()?,
        samples: window.len(),
    })
}

fn parse(line: &str, at: Duration) -> Option<ResourceSample> {
    let mut fields = line.split_whitespace().map(|f| f.parse::<u64>().ok());
    Some(ResourceSample {
        at_ms: u64::try_from(at.as_millis()).ok()?,
        anon_bytes: fields.next()??,
        current_bytes: fields.next()??,
        cpu_usec: fields.next()??,
        fds: fields.next()??,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_sample_line() {
        assert_eq!(
            parse("100 200 3000 42", Duration::from_millis(1500)),
            Some(ResourceSample {
                at_ms: 1500,
                anon_bytes: 100,
                current_bytes: 200,
                cpu_usec: 3000,
                fds: 42
            })
        );
        assert_eq!(parse("100 200", Duration::ZERO), None);
    }

    #[test]
    fn summarises_a_window() {
        let s = |at_ms, anon, cpu| ResourceSample {
            at_ms,
            anon_bytes: anon,
            current_bytes: anon * 2,
            cpu_usec: cpu,
            fds: 10,
        };
        let samples = [
            s(0, 999, 0),
            s(1000, 100, 1_000_000),
            s(2000, 300, 3_000_000),
            s(3000, 999, 9_000_000),
        ];
        let summary = summarize(&samples, 1000, 2000).unwrap();
        assert_eq!(summary.peak_anon_bytes, 300);
        assert!((summary.mean_anon_bytes - 200.0).abs() < 1e-9);
        assert!((summary.cpu_seconds - 2.0).abs() < 1e-9);
        assert_eq!((summary.peak_current_bytes, summary.samples), (600, 2));
    }
}
