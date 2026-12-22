//! A stand-in for the embedding provider in tests, and what talks to it.

use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::{Embedder, RateLimiter};
use crate::definition::{AutoEmbed, Bounded, EmbedQuantization, Modality};
use crate::replication::limits::Slots;

/// How long the stand-in takes to answer.
pub const ANSWER: Duration = Duration::from_millis(300);

/// Requests the stand-in has now, the most it had at once, and all it answered.
#[derive(Default)]
pub struct Requests {
    open: AtomicUsize,
    pub most: AtomicUsize,
    pub answered: AtomicUsize,
    /// The status of every answer when set; it then has no embeddings.
    pub status: AtomicU16,
    /// The texts of every request.
    pub inputs: Mutex<Vec<Vec<String>>>,
}

/// Starts a provider that answers each text with an embedding of one dimension of 0.0, and
/// returns its endpoint.
pub async fn provider(requests: Arc<Requests>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            tokio::spawn(answer(connection, requests.clone()));
        }
    });
    format!("http://{address}")
}

/// A client of the provider at `endpoint` that sends `threads` requests at a time.
pub fn embedder(endpoint: String, threads: usize) -> Embedder {
    Embedder {
        http: reqwest::Client::new(),
        endpoint,
        query_key: String::new(),
        indexing_key: String::new(),
        limiter: RateLimiter::new(&None),
        turns: Slots::new("a turn of this test", threads),
        is_view_writer: true,
    }
}

/// An autoEmbed field at `path`.
pub fn field(path: &str, dimensions: i32, quantization: EmbedQuantization) -> AutoEmbed {
    AutoEmbed {
        path: path.to_owned(),
        model: "voyage-4".to_owned(),
        modality: Modality("text".to_owned()),
        indexing_method: Default::default(),
        hnsw_options: None,
        num_dimensions: Some(Bounded(dimensions)),
        quantization: Some(quantization),
        similarity: None,
    }
}

async fn answer(mut connection: TcpStream, requests: Arc<Requests>) {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    let body = loop {
        let read = connection.read(&mut buffer).await.unwrap();
        request.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&request);
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let length = head.lines().find_map(|line| line.to_lowercase().strip_prefix("content-length: ")?.parse::<usize>().ok());
        if body.len() >= length.unwrap_or(0) {
            break body.to_owned();
        }
    };
    let input = serde_json::from_str::<serde_json::Value>(&body).unwrap()["input"].as_array().cloned().unwrap_or_default();
    let texts = input.len();
    requests.inputs.lock().unwrap().push(input.iter().filter_map(|text| Some(text.as_str()?.to_owned())).collect());
    requests.most.fetch_max(requests.open.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
    tokio::time::sleep(ANSWER).await;
    requests.open.fetch_sub(1, Ordering::Relaxed);
    requests.answered.fetch_add(1, Ordering::Relaxed);
    let embeddings = vec![r#"{"embedding": "AAAAAA=="}"#; texts].join(", ");
    let (status, body) = match requests.status.load(Ordering::Relaxed) {
        0 => (200, format!(r#"{{"data": [{embeddings}]}}"#)),
        status => (status, String::new()),
    };
    let reply = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    connection.write_all(reply.as_bytes()).await.unwrap();
}
