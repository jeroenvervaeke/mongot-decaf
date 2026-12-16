//! Loads a Hugging Face dataset into the replica set: the first rows of each config in file
//! order, with the generated fields, minus the held-out rows.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bson::{Bson, Document};
use mongodb::Collection;
use parquet::file::reader::{FileReader, SerializedFileReader};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use tokio::sync::mpsc;

use super::generated::{Fields, Generated};
use super::huggingface::{Hub, HubError, ReadError, RemoteFile, read_rows};
use crate::datasets::Dataset;
use crate::generate::Pools;
use crate::pools::PoolBuilder;

/// Documents per insert.
const BATCH: usize = 1000;
/// The database of held-out rows that inserts and updates use.
pub const HELD_OUT_DB: &str = "bench_heldout";

/// What a load put into the replica set.
pub struct Loaded {
    pub documents: u64,
    pub pools: Pools,
}

#[derive(Debug, thiserror::Error)]
pub enum NamedError {
    #[error("dataset {0} has no Hugging Face source")]
    NoSource(String),
    #[error("dataset {0} names no target namespace")]
    NoNamespace(String),
    #[error(transparent)]
    Hub(#[from] HubError),
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error("cannot read {0}: {1}")]
    Metadata(PathBuf, String),
    #[error("cannot insert: {0}")]
    Insert(#[from] mongodb::error::Error),
    #[error("the reader task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

/// One config's part of a load.
struct Part {
    config: Option<String>,
    rows: Option<u64>,
}

/// Loads `dataset` at `commit` through `client`, caching downloads in `cache`. `max_rows` caps
/// the rows per config, for runs on small machines.
pub async fn load(
    client: &mongodb::Client,
    hub: &Hub,
    cache: &Path,
    id: &str,
    dataset: &Dataset,
    commit: &str,
    max_rows: Option<u64>,
) -> Result<Loaded, NamedError> {
    let source = dataset
        .source
        .as_ref()
        .ok_or_else(|| NamedError::NoSource(id.to_owned()))?;
    let ns = source
        .ns
        .as_ref()
        .or(dataset.target_ns.as_ref())
        .ok_or_else(|| NamedError::NoNamespace(id.to_owned()))?;
    let (db, coll) = ns
        .split_once('.')
        .ok_or_else(|| NamedError::NoNamespace(id.to_owned()))?;
    let collection: Collection<Document> = client.database(db).collection(coll);
    let held_out_collection: Collection<Document> = client.database(HELD_OUT_DB).collection(coll);
    let cap = |rows: Option<u64>| match (rows, max_rows) {
        (Some(r), Some(m)) => Some(r.min(m)),
        (r, m) => r.or(m),
    };
    let parts: Vec<Part> = if source.configs.is_empty() {
        vec![Part {
            config: source.config.clone(),
            rows: cap(source.rows),
        }]
    } else {
        source
            .configs
            .iter()
            .map(|c| Part {
                config: Some(c.clone()),
                rows: cap(source.rows_per_config),
            })
            .collect()
    };
    let seed = dataset.seed.unwrap_or(0);
    let fields = if dataset.vector_field.is_some() {
        Fields::Vector
    } else if dataset.generated.contains_key("category") {
        Fields::Text
    } else {
        Fields::None
    };
    let mut generated = Generated::new(fields, seed);
    let mut pools = PoolBuilder::new(dataset.pools.clone(), seed);
    let mut vectors: Vec<Vec<f64>> = Vec::new();
    let mut documents = 0;
    let multilingual = !source.configs.is_empty();
    for part in parts {
        let files = hub
            .parquet_files(&source.repo, commit, part.config.as_deref())
            .await?;
        let (paths, total) =
            download_until(hub, &source.repo, commit, &files, cache, part.rows).await?;
        let held_out = held_out_rows(dataset, total, seed);
        let columns = columns(dataset, multilingual);
        let (tx, mut rx) = mpsc::channel::<Document>(BATCH * 4);
        let limit = total;
        let reader = tokio::task::spawn_blocking(move || -> Result<(), NamedError> {
            let mut sent: u64 = 0;
            for path in paths {
                read_rows(&path, &columns, |row| {
                    sent += 1;
                    sent <= limit && tx.blocking_send(row).is_ok()
                })?;
                if sent >= limit {
                    break;
                }
            }
            Ok(())
        });
        let mut batch = Vec::with_capacity(BATCH);
        let mut held = Vec::new();
        let mut index: u64 = 0;
        while let Some(row) = rx.recv().await {
            let mut document = shape(row, part.config.as_deref(), multilingual);
            generated.add(&mut document);
            let is_held_out = held_out.contains(&index);
            index += 1;
            if is_held_out {
                match &dataset.vector_field {
                    Some(field) => vectors.extend(vector(&document, field)),
                    None => held.push(document),
                }
                continue;
            }
            pools.add(&document);
            batch.push(document);
            if batch.len() == BATCH {
                documents += insert(&collection, std::mem::take(&mut batch)).await?;
            }
        }
        documents += insert(&collection, batch).await?;
        insert(&held_out_collection, held).await?;
        reader.await??;
    }
    Ok(Loaded {
        documents,
        pools: pools.finish(dataset.vocabulary, vectors),
    })
}

/// Downloads files in path order until they hold `rows` rows, and returns their paths and the
/// rows to read from them.
async fn download_until(
    hub: &Hub,
    repo: &str,
    commit: &str,
    files: &[RemoteFile],
    cache: &Path,
    rows: Option<u64>,
) -> Result<(Vec<PathBuf>, u64), NamedError> {
    let mut paths = Vec::new();
    let mut total: u64 = 0;
    for file in files {
        if rows.is_some_and(|r| total >= r) {
            break;
        }
        tracing::info!(file = %file.path, size = file.size, "downloading");
        let path = hub.download(repo, commit, file, cache).await?;
        total += row_count(&path)?;
        paths.push(path);
    }
    Ok((paths, rows.map_or(total, |r| r.min(total))))
}

fn row_count(path: &Path) -> Result<u64, NamedError> {
    let file = std::fs::File::open(path)
        .map_err(|e| NamedError::Metadata(path.to_owned(), e.to_string()))?;
    let reader = SerializedFileReader::new(file)
        .map_err(|e| NamedError::Metadata(path.to_owned(), e.to_string()))?;
    u64::try_from(reader.metadata().file_metadata().num_rows())
        .map_err(|e| NamedError::Metadata(path.to_owned(), e.to_string()))
}

/// The row numbers kept out of the snapshot, sampled with the dataset seed.
fn held_out_rows(dataset: &Dataset, total: u64, seed: u64) -> HashSet<u64> {
    let count = dataset
        .held_out
        .or(dataset
            .queries
            .map(|q| u64::try_from(q.held_out).unwrap_or(0)))
        .unwrap_or(0)
        .min(total);
    let (Ok(total), Ok(count)) = (usize::try_from(total), usize::try_from(count)) else {
        return HashSet::new();
    };
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    rand::seq::index::sample(&mut rng, total, count)
        .into_iter()
        .filter_map(|i| u64::try_from(i).ok())
        .collect()
}

/// Source columns and the fields they become.
fn columns(dataset: &Dataset, multilingual: bool) -> Vec<(String, String)> {
    if multilingual {
        return [("_id", "_id"), ("title", "title"), ("text", "text")]
            .map(|(c, f)| (c.to_owned(), f.to_owned()))
            .to_vec();
    }
    dataset
        .columns
        .iter()
        .map(|(c, f)| (c.clone(), f.clone()))
        .collect()
}

/// For a multilingual load: `_id` is `<config>:<id>` and `text` goes into the field named after
/// the config.
fn shape(mut row: Document, config: Option<&str>, multilingual: bool) -> Document {
    if let (true, Some(config)) = (multilingual, config) {
        if let Some(id) = row.remove("_id") {
            let id = if let Bson::String(s) = id {
                s
            } else {
                id.to_string()
            };
            row.insert("_id", format!("{config}:{id}"));
        }
        if let Some(text) = row.remove("text") {
            row.insert(config, text);
        }
    }
    row
}

fn vector(document: &Document, field: &str) -> Option<Vec<f64>> {
    let value = document.get(field)?;
    if let Bson::Array(values) = value {
        return values.iter().map(Bson::as_f64).collect();
    }
    let Bson::Binary(binary) = value else {
        return None;
    };
    {
        match bson::binary::Vector::try_from(binary).ok()? {
            bson::binary::Vector::Int8(values) => Some(values.into_iter().map(f64::from).collect()),
            bson::binary::Vector::Float32(values) => {
                Some(values.into_iter().map(f64::from).collect())
            }
            bson::binary::Vector::PackedBit(_) => None,
        }
    }
}

async fn insert(
    collection: &Collection<Document>,
    batch: Vec<Document>,
) -> Result<u64, NamedError> {
    if batch.is_empty() {
        return Ok(0);
    }
    let n = u64::try_from(batch.len()).unwrap_or(0);
    collection.insert_many(batch).ordered(false).await?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn multilingual_rows_get_a_config_prefixed_id_and_a_field_per_language() {
        let row = doc! { "_id": "20231101.de_1_0", "title": "T", "text": "Hallo" };
        assert_eq!(
            shape(row, Some("de"), true),
            doc! { "title": "T", "_id": "de:20231101.de_1_0", "de": "Hallo" }
        );
    }

    #[test]
    fn single_source_rows_are_kept_as_they_are() {
        let row = doc! { "_id": "1", "text": "hello" };
        assert_eq!(shape(row.clone(), Some("en"), false), row);
    }

    #[test]
    fn vectors_are_read_from_arrays_and_int8_binaries() {
        let array = doc! { "v": [0.5, -1.0] };
        assert_eq!(vector(&array, "v"), Some(vec![0.5, -1.0]));
        let int8 = doc! { "v": bson::Binary::from(bson::binary::Vector::Int8(vec![3, -4])) };
        assert_eq!(vector(&int8, "v"), Some(vec![3.0, -4.0]));
    }
}
