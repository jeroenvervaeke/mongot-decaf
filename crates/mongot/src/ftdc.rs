//! FTDC (full-time diagnostic data capture): a sample of every meter per period, in
//! `<dataPath>/diagnostic.data`. The files have mongod's layout, so its tools read them: a
//! `metrics.<time>-<n>` archive is a metadata document and then compressed chunks of samples,
//! and `metrics.interim` is the chunk that is not full yet (`Ftdc`, `FtdcFileManager`).

use std::fs::File;
use std::io::{Result, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use bson::spec::BinarySubtype;
use bson::{Binary, Bson, DateTime, Document, doc};
use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::config;

const LOGGER: &str = "com.xgen.mongot.metrics.ftdc.FtdcFileManager";
const REPORTER: &str = "com.xgen.mongot.metrics.ftdc.FtdcScheduledReporter";
const SAMPLES_PER_INTERIM_UPDATE: usize = 10;
const SAMPLES_PER_CHUNK: usize = 50;
const MAX_FILES: usize = 300;
const DISK_FULL_LOG_PERIOD: Duration = Duration::from_secs(300);

pub struct Ftdc {
    directory: PathBuf,
    directory_size: u64,
    file_size: u64,
    /// What every archive starts with.
    metadata: Document,
    archive: PathBuf,
    chunk: Option<Chunk>,
}

/// Consecutive samples of the same meters.
struct Chunk {
    start: DateTime,
    /// The first sample, which tells the names and the order of the meters.
    first: Document,
    samples: Vec<Vec<i64>>,
}

impl Ftdc {
    /// Creates the directory and a new archive, and moves the samples that a killed process left
    /// in the interim file into the archive.
    pub fn initialize(data_path: &Path, config: &config::Ftdc, metadata: Document) -> Result<Self> {
        let megabytes = |size: i32| u64::from(size.unsigned_abs()) << 20;
        let (directory_size, file_size) = (megabytes(config.directory_size_mb), megabytes(config.file_size_mb));
        let directory = data_path.join("diagnostic.data");
        std::fs::create_dir_all(&directory)?;
        let mut ftdc = Self { directory, directory_size, file_size, metadata, archive: PathBuf::new(), chunk: None };
        ftdc.start_archive()?;
        if let Ok(interim) = std::fs::read(ftdc.interim()) {
            crate::info!(LOGGER, "found interim file, recovering");
            match bson::deserialize_from_slice::<Document>(&interim) {
                Ok(_) => ftdc.archive(&interim)?,
                Err(e) => {
                    crate::info!(LOGGER, "failed reading interim file, possibly corrupt", "exceptionMessage" => e.to_string());
                    std::fs::remove_file(ftdc.interim())?;
                }
            }
        }
        ftdc.remove_old_files()?;
        Ok(ftdc)
    }

    /// Adds a sample of the meters every period, until the task is aborted.
    pub async fn report(mut self, period: Duration) {
        let mut disk_was_full: Option<Instant> = None;
        loop {
            tokio::time::sleep(period).await;
            let Err(e) = tokio::task::block_in_place(|| self.add(DateTime::now(), crate::metrics::sample())) else { continue };
            // What could not be written is dropped, or it would pile up in memory.
            self.chunk = None;
            if e.kind() != std::io::ErrorKind::StorageFull {
                crate::error!(REPORTER, "error adding ftdc sample", "stack_trace" => e.to_string());
            } else if disk_was_full.is_none_or(|logged| logged.elapsed() > DISK_FULL_LOG_PERIOD) {
                disk_was_full = Some(Instant::now());
                crate::warn!(REPORTER, "Skipping ftdc sample: no space left on device", "stack_trace" => e.to_string());
            }
        }
    }

    fn add(&mut self, time: DateTime, meters: Document) -> Result<()> {
        // The tools take the first metric for the time of the sample.
        let mut sample = doc! {"start": time.timestamp_millis()};
        sample.extend(meters);
        let is_other = |chunk: &mut Chunk| !chunk.first.keys().eq(sample.keys());
        if let Some(finished) = self.chunk.take_if(is_other) {
            self.archive(&finished.compress()?)?;
        }
        let chunk = self.chunk.get_or_insert_with(|| Chunk { start: time, first: sample.clone(), samples: Vec::new() });
        chunk.samples.push(sample.values().map(number).collect());
        let count = chunk.samples.len();
        if count >= SAMPLES_PER_CHUNK {
            let finished = chunk.compress()?;
            self.chunk = None;
            self.archive(&finished)?;
        } else if count.is_multiple_of(SAMPLES_PER_INTERIM_UPDATE) {
            let unfinished = chunk.compress()?;
            let written = self.directory.join("metrics.interim.temp");
            std::fs::write(&written, unfinished)?;
            std::fs::rename(written, self.interim())?;
        }
        Ok(())
    }

    /// Appends a document to the archive, which holds everything that the interim file does.
    fn archive(&mut self, document: &[u8]) -> Result<()> {
        append(File::options().append(true).open(&self.archive)?, document)?;
        if self.interim().exists() {
            std::fs::remove_file(self.interim())?;
        }
        if std::fs::metadata(&self.archive)?.len() > self.file_size {
            self.start_archive()?;
        }
        self.remove_old_files()
    }

    fn start_archive(&mut self) -> Result<()> {
        let now = jiff::Timestamp::now().strftime("%Y-%m-%dT%H-%M-%SZ").to_string();
        let mut names = (0..10_000).map(|n| self.directory.join(format!("metrics.{now}-{n:05}")));
        let unused = names.find(|name| !name.exists());
        self.archive = unused.ok_or_else(|| std::io::Error::other(format!("maximum ftdc files written for this second {now}")))?;
        let mut metadata = doc! {"start": DateTime::now(), "type": "mongot"};
        metadata.extend(self.metadata.clone());
        let document = encoded(&doc! {"_id": DateTime::now(), "type": 0, "doc": metadata})?;
        append(File::create_new(&self.archive)?, &document)
    }

    /// Deletes the oldest files until the others fit the limits. The current archive does not
    /// count.
    fn remove_old_files(&self) -> Result<()> {
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(&self.directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            files.push((metadata.modified()?, metadata.len(), entry.path()));
        }
        files.retain(|(_, _, path)| *path != self.archive);
        files.sort();
        let mut size: u64 = files.iter().map(|(_, size, _)| size).sum();
        let mut count = files.len();
        for (_, length, path) in files {
            if size <= self.directory_size && count <= MAX_FILES {
                break;
            }
            std::fs::remove_file(path)?;
            (size, count) = (size - length, count - 1);
        }
        Ok(())
    }

    fn interim(&self) -> PathBuf {
        self.directory.join("metrics.interim")
    }
}

impl Chunk {
    /// The chunk as a document: the first sample, then the differences between the samples meter
    /// by meter, as numbers of variable length (`FtdcCompressor`).
    fn compress(&self) -> Result<Vec<u8>> {
        let mut data = encoded(&self.first)?;
        let meters = self.samples.first().map_or(0, Vec::len);
        data.extend(length(meters)?);
        data.extend(length(self.samples.len().saturating_sub(1))?);
        for meter in 0..meters {
            let values: Vec<i64> = self.samples.iter().filter_map(|sample| sample.get(meter).copied()).collect();
            let mut differences = values.iter().zip(values.iter().skip(1)).map(|(a, b)| b.wrapping_sub(*a)).peekable();
            while let Some(difference) = differences.next() {
                pack(difference.cast_unsigned(), &mut data);
                if difference == 0 {
                    // A run of zeros is a zero and the number of zeros that follow it.
                    let following = std::iter::from_fn(|| differences.next_if_eq(&0)).fold(0, |count, _| count + 1);
                    pack(following, &mut data);
                }
            }
        }
        let mut bytes = length(data.len())?.to_vec();
        let mut encoder = ZlibEncoder::new(&mut bytes, Compression::default());
        encoder.write_all(&data)?;
        encoder.finish()?;
        encoded(&doc! {"_id": self.start, "type": 1, "data": Binary { subtype: BinarySubtype::Generic, bytes }})
    }
}

/// The low 7 bits first; the high bit of a byte says that more follow.
/// The value without the fields that are null at any depth: the reference leaves options that are
/// not set out of the metadata.
pub fn without_nulls(value: Bson) -> Bson {
    match value {
        Bson::Document(document) => {
            let set = document.into_iter().filter(|(_, value)| *value != Bson::Null);
            Bson::Document(set.map(|(key, value)| (key, without_nulls(value))).collect())
        }
        Bson::Array(values) => Bson::Array(values.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

fn pack(mut number: u64, to: &mut Vec<u8>) {
    loop {
        let [low, ..] = number.to_le_bytes();
        number >>= 7;
        if number == 0 {
            return to.push(low & 0x7F);
        }
        to.push(low | 0x80);
    }
}

#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the reference truncates too")]
fn number(value: &Bson) -> i64 {
    match value {
        Bson::Int64(value) => *value,
        Bson::Double(value) => *value as i64,
        _ => 0,
    }
}

fn length(length: usize) -> Result<[u8; 4]> {
    Ok(i32::try_from(length).map_err(std::io::Error::other)?.to_le_bytes())
}

fn encoded(document: &Document) -> Result<Vec<u8>> {
    bson::serialize_to_vec(document).map_err(std::io::Error::other)
}

fn append(mut file: File, document: &[u8]) -> Result<()> {
    file.write_all(document)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ftdc(megabytes: u64) -> Ftdc {
        let path = std::env::temp_dir().join(format!("mongot-ftdc-{}", bson::oid::ObjectId::new()));
        let mut ftdc = Ftdc::initialize(&path, &config::Ftdc::default(), doc! {"serverId": "x"}).unwrap();
        ftdc.directory_size = megabytes << 20;
        ftdc
    }

    #[test]
    fn options_that_are_not_set_are_left_out_of_the_metadata() {
        let configuration = doc! {"a": null, "b": {"c": null, "d": 1}, "e": [{"f": null}]};
        assert_eq!(without_nulls(configuration.into()), Bson::Document(doc! {"b": {"d": 1}, "e": [{}]}));
    }

    fn documents(path: &Path) -> Vec<Document> {
        let bytes = std::fs::read(path).unwrap();
        let mut rest = bytes.as_slice();
        std::iter::from_fn(|| (!rest.is_empty()).then(|| Document::from_reader(&mut rest).unwrap())).collect()
    }

    fn add(ftdc: &mut Ftdc, samples: usize, name: &str) {
        for n in 0..samples {
            ftdc.add(DateTime::from_millis(1000 + i64::try_from(n).unwrap()), doc! {name: 1.5, "b": if n < 3 { 7_i64 } else { -300 }})
                .unwrap();
        }
    }

    #[test]
    fn a_chunk_has_the_first_sample_and_the_packed_differences() {
        let mut ftdc = ftdc(1);
        add(&mut ftdc, SAMPLES_PER_CHUNK, "a");
        let archive = documents(&ftdc.archive);
        assert_eq!(archive[0].get_document("doc").unwrap().get_str("type").unwrap(), "mongot");
        assert_eq!(archive[1].get_datetime("_id").unwrap().timestamp_millis(), 1000);
        let data = archive[1].get_binary_generic("data").unwrap();
        let mut unpacked = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&data[4..]), &mut unpacked).unwrap();
        assert_eq!(data[..4], i32::try_from(unpacked.len()).unwrap().to_le_bytes());
        let mut rest = unpacked.as_slice();
        assert_eq!(Document::from_reader(&mut rest).unwrap(), doc! {"start": 1000_i64, "a": 1.5, "b": 7_i64});
        // 3 meters, 49 differences: 49 times 1; 49 zeros; 2 zeros, -307 and 46 zeros.
        let minus_307 = [0xCD, 0xFD, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
        let expected = [&[3, 0, 0, 0, 49, 0, 0, 0][..], &[1; 49], &[0, 48], &[0, 1], &minus_307, &[0, 45]].concat();
        assert_eq!(rest, expected);
        std::fs::remove_dir_all(ftdc.directory.parent().unwrap()).unwrap();
    }

    #[test]
    fn new_meters_start_a_new_chunk_and_a_restart_keeps_the_interim_one() {
        let mut first = ftdc(1);
        add(&mut first, 12, "a");
        assert_eq!(documents(&first.interim()).len(), 1);
        add(&mut first, 10, "c");
        assert_eq!(documents(&first.archive).len(), 2);
        let path = first.directory.parent().unwrap().to_owned();
        let second = Ftdc::initialize(&path, &config::Ftdc::default(), doc! {}).unwrap();
        assert_eq!(documents(&second.archive).len(), 2);
        assert!(!second.interim().exists() && second.archive != first.archive);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_full_archive_is_rotated_and_the_oldest_files_go_when_the_directory_is_full() {
        let mut ftdc = ftdc(0);
        let oldest = ftdc.archive.clone();
        ftdc.file_size = 0;
        add(&mut ftdc, SAMPLES_PER_CHUNK, "a");
        assert!(ftdc.archive != oldest && !oldest.exists(), "only the current archive stays");
        ftdc.directory_size = 1 << 20;
        add(&mut ftdc, SAMPLES_PER_CHUNK, "a");
        assert_eq!(std::fs::read_dir(&ftdc.directory).unwrap().count(), 2);
        std::fs::remove_dir_all(ftdc.directory.parent().unwrap()).unwrap();
    }
}
