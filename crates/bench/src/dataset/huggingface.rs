//! Hugging Face sources: resolve a revision to a commit, list a config's parquet files sorted by
//! path, download them once, and read their rows in file order as BSON documents.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bson::binary::{Binary, Vector};
use bson::{Bson, Document};
use futures::StreamExt;
use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::{Field, Row};
use parquet::schema::types::Type;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

const API: &str = "https://huggingface.co/api/datasets";
const FILES: &str = "https://huggingface.co/datasets";
/// Files are hundreds of MB; a download may take long.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(3600);

/// One parquet file of a source.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error("request to {0} failed: {1}")]
    Http(String, reqwest::Error),
    #[error("{0} answered {1}")]
    Status(String, reqwest::StatusCode),
    #[error("cannot write {0}: {1}")]
    Write(PathBuf, std::io::Error),
    #[error("{0} has no parquet files under {1}")]
    NoFiles(String, String),
}

#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error("cannot open {0}: {1}")]
    Open(PathBuf, String),
    #[error("{0}: column {1} does not exist")]
    NoColumn(PathBuf, String),
    #[error("{0}: {1}")]
    Parquet(PathBuf, parquet::errors::ParquetError),
}

#[derive(Deserialize)]
struct Revision {
    sha: String,
}

#[derive(Deserialize)]
struct TreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: u64,
}

/// A client for the Hub's public API.
pub struct Hub {
    http: reqwest::Client,
}

impl Hub {
    pub fn new() -> Result<Self, HubError> {
        let http = reqwest::Client::builder()
            .user_agent("mongot-bench")
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| HubError::Http("client".into(), e))?;
        Ok(Self { http })
    }

    /// The commit a revision such as `main` points to.
    pub async fn resolve(&self, repo: &str, revision: &str) -> Result<String, HubError> {
        let url = format!("{API}/{repo}/revision/{revision}");
        let revision: Revision = self.get_json(&url).await?;
        Ok(revision.sha)
    }

    /// The parquet files of a config at a commit, sorted by path. A source without configs keeps
    /// its files under `data/`.
    pub async fn parquet_files(
        &self,
        repo: &str,
        commit: &str,
        config: Option<&str>,
    ) -> Result<Vec<RemoteFile>, HubError> {
        let dir = config.unwrap_or("data");
        let url = format!("{API}/{repo}/tree/{commit}/{dir}");
        let entries: Vec<TreeEntry> = self.get_json(&url).await?;
        let mut files: Vec<RemoteFile> = entries
            .into_iter()
            .filter(|e| e.kind == "file" && e.path.ends_with(".parquet"))
            .map(|e| RemoteFile {
                path: e.path,
                size: e.size,
            })
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        if files.is_empty() {
            return Err(HubError::NoFiles(repo.to_owned(), dir.to_owned()));
        }
        Ok(files)
    }

    /// Downloads a file into `cache` unless a file of the right size is there, and returns its
    /// path.
    pub async fn download(
        &self,
        repo: &str,
        commit: &str,
        file: &RemoteFile,
        cache: &Path,
    ) -> Result<PathBuf, HubError> {
        let target = cache.join(repo).join(commit).join(&file.path);
        if std::fs::metadata(&target).is_ok_and(|m| m.len() == file.size) {
            return Ok(target);
        }
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir).map_err(|e| HubError::Write(dir.to_owned(), e))?;
        }
        let url = format!("{FILES}/{repo}/resolve/{commit}/{}", file.path);
        let response = self
            .http
            .get(&url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|e| HubError::Http(url.clone(), e))?;
        if !response.status().is_success() {
            return Err(HubError::Status(url, response.status()));
        }
        let partial = target.with_extension("partial");
        let mut out = tokio::fs::File::create(&partial)
            .await
            .map_err(|e| HubError::Write(partial.clone(), e))?;
        let mut body = response.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| HubError::Http(url.clone(), e))?;
            out.write_all(&chunk)
                .await
                .map_err(|e| HubError::Write(partial.clone(), e))?;
        }
        out.flush()
            .await
            .map_err(|e| HubError::Write(partial.clone(), e))?;
        std::fs::rename(&partial, &target).map_err(|e| HubError::Write(target.clone(), e))?;
        Ok(target)
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T, HubError> {
        let response = self
            .http
            .get(url)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| HubError::Http(url.to_owned(), e))?;
        if !response.status().is_success() {
            return Err(HubError::Status(url.to_owned(), response.status()));
        }
        response
            .json()
            .await
            .map_err(|e| HubError::Http(url.to_owned(), e))
    }
}

/// Reads the rows of a parquet file with only `columns`, renamed to their document fields, and
/// calls `each` with every document in file order until it returns `false`. Blocking.
pub fn read_rows(
    path: &Path,
    columns: &[(String, String)],
    mut each: impl FnMut(Document) -> bool,
) -> Result<(), ReadError> {
    let file =
        std::fs::File::open(path).map_err(|e| ReadError::Open(path.to_owned(), e.to_string()))?;
    let reader =
        SerializedFileReader::new(file).map_err(|e| ReadError::Parquet(path.to_owned(), e))?;
    let schema = reader.metadata().file_metadata().schema();
    let mut fields = Vec::new();
    for (column, _) in columns {
        let field = schema
            .get_fields()
            .iter()
            .find(|f| f.name() == column)
            .ok_or_else(|| ReadError::NoColumn(path.to_owned(), column.clone()))?;
        fields.push(std::sync::Arc::clone(field));
    }
    let projection = Type::group_type_builder("schema")
        .with_fields(fields)
        .build()
        .map_err(|e| ReadError::Parquet(path.to_owned(), e))?;
    let rows = reader
        .get_row_iter(Some(projection))
        .map_err(|e| ReadError::Parquet(path.to_owned(), e))?;
    for row in rows {
        let row = row.map_err(|e| ReadError::Parquet(path.to_owned(), e))?;
        if !each(document(&row, columns)) {
            break;
        }
    }
    Ok(())
}

fn document(row: &Row, columns: &[(String, String)]) -> Document {
    let mut out = Document::new();
    for (name, value) in row.get_column_iter() {
        let field = columns
            .iter()
            .find(|(column, _)| column == name)
            .map_or(name.as_str(), |(_, field)| field.as_str());
        out.insert(field, bson(value));
    }
    out
}

/// A parquet value as BSON. A list of int8 becomes a BSON int8 vector; other lists become arrays.
fn bson(field: &Field) -> Bson {
    match field {
        Field::Null => Bson::Null,
        Field::Bool(v) => Bson::Boolean(*v),
        Field::Byte(v) => Bson::Int32(i32::from(*v)),
        Field::Short(v) => Bson::Int32(i32::from(*v)),
        Field::Int(v) => Bson::Int32(*v),
        Field::Long(v) => Bson::Int64(*v),
        Field::UByte(v) => Bson::Int32(i32::from(*v)),
        Field::UShort(v) => Bson::Int32(i32::from(*v)),
        Field::UInt(v) => Bson::Int64(i64::from(*v)),
        Field::ULong(v) => i64::try_from(*v).map_or(Bson::Double(f64::MAX), Bson::Int64),
        Field::Float16(v) => Bson::Double(f64::from(f32::from(*v))),
        Field::Float(v) => Bson::Double(f64::from(*v)),
        Field::Double(v) => Bson::Double(*v),
        Field::Str(v) => Bson::String(v.clone()),
        Field::Bytes(v) => Bson::Binary(Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: v.data().to_vec(),
        }),
        Field::ListInternal(list) => {
            let elements = list.elements();
            let bytes: Option<Vec<i8>> = elements
                .iter()
                .map(|e| {
                    if let Field::Byte(b) = e {
                        Some(*b)
                    } else {
                        None
                    }
                })
                .collect();
            match bytes {
                Some(bytes) if !bytes.is_empty() => Bson::Binary(Binary::from(Vector::Int8(bytes))),
                Some(_) | None => Bson::Array(elements.iter().map(bson).collect()),
            }
        }
        Field::Group(row) => Bson::Document(
            row.get_column_iter()
                .map(|(k, v)| (k.clone(), bson(v)))
                .collect(),
        ),
        Field::MapInternal(_)
        | Field::Decimal(_)
        | Field::Date(_)
        | Field::TimeMillis(_)
        | Field::TimeMicros(_)
        | Field::TimestampMillis(_)
        | Field::TimestampMicros(_) => Bson::String(field.to_string()),
    }
}
