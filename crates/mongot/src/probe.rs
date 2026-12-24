//! `--internalHealthCheck`: asks `/health` of the server that the same config starts, for the
//! image's HEALTHCHECK. The image has no HTTP client to do it.

use std::process::ExitCode;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::config::Config;
use crate::config::cli::Cli;

/// Docker gives a check 30 s by default; an answer takes milliseconds.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Exits 0 when the server answers `/health` with 200, and 1 otherwise, as Docker expects.
pub async fn run(cli: &Cli) -> ExitCode {
    let address = match Config::load(cli) {
        Ok((config, _)) => config.health_address().to_owned(),
        Err(error) => {
            eprintln!("failed to parse config file: {error}");
            return ExitCode::FAILURE;
        }
    };
    match tokio::time::timeout(TIMEOUT, status(&address)).await {
        Ok(Ok(200)) => ExitCode::SUCCESS,
        Ok(Ok(code)) => {
            eprintln!("{address}/health answered {code}");
            ExitCode::FAILURE
        }
        Ok(Err(error)) => {
            eprintln!("{address}/health: {error}");
            ExitCode::FAILURE
        }
        Err(_) => {
            eprintln!("{address}/health did not answer within {TIMEOUT:?}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum StatusError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("the answer is not HTTP")]
    NotHttp,
}

/// The status code of `GET /health` at `address`.
async fn status(address: &str) -> Result<u16, StatusError> {
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await?;
    let line = answer.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let code = std::str::from_utf8(line).ok().and_then(|line| line.split(' ').nth(1));
    code.and_then(|code| code.parse().ok()).ok_or(StatusError::NotHttp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use tokio::net::TcpListener;

    /// A server that answers one request with `answer`.
    async fn answering(answer: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
        });
        address
    }

    #[rstest]
    #[case("HTTP/1.1 200 OK\r\ncontent-length: 20\r\n\r\n{\"status\":\"SERVING\"}", 200)]
    #[case("HTTP/1.1 503 Service Unavailable\r\n\r\n{\"status\":\"NOT_SERVING\"}", 503)]
    #[tokio::test]
    async fn reads_the_status_code(#[case] answer: &'static str, #[case] code: u16) {
        assert_eq!(status(&answering(answer).await).await.unwrap(), code);
    }

    #[tokio::test]
    async fn an_answer_that_is_not_http_is_an_error() {
        assert!(matches!(status(&answering("hello").await).await, Err(StatusError::NotHttp)));
    }

    #[tokio::test]
    async fn no_server_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        drop(listener);
        assert!(matches!(status(&address).await, Err(StatusError::Io(_))));
    }
}
