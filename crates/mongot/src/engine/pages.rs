//! The cache of pages read from the files of indexes, which every index shares. A page ends with
//! its CRC32 in the file, which is checked when the page is read, so that a page in the cache is
//! known to be what was written.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use quick_cache::sync::Cache;

/// The bytes the cache holds before the memory monitor first sizes it.
const FIRST_BYTES: u64 = 64 << 20;
/// The pages of 4 kB that fit in [`FIRST_BYTES`].
const FIRST_PAGES: usize = 16 << 10;

/// The values of a page, as the cache holds them.
#[derive(Debug, Clone)]
pub enum Page {
    F32(Arc<[f32]>),
    I8(Arc<[i8]>),
    U8(Arc<[u8]>),
}

/// A number for a file that no other file has, to key its pages.
pub fn file_id() -> u64 {
    static IDS: AtomicU64 = AtomicU64::new(0);
    IDS.fetch_add(1, Ordering::Relaxed)
}

/// Whether a page that is read goes into the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caching {
    Keep,
    /// For a read of every page once, as a rewrite does, which would push out the pages that
    /// queries use.
    Pass,
}

/// The page `number` of the file `id`, which `read` gives when it is not in the cache.
pub fn page(id: u64, number: u64, caching: Caching, read: impl FnOnce() -> io::Result<Page>) -> io::Result<Page> {
    #[cfg(test)]
    let read = || {
        LOADS.fetch_add(1, Ordering::Relaxed);
        read()
    };
    match caching {
        Caching::Keep => cache().get_or_insert_with(&(id, number), read),
        Caching::Pass => cache().get(&(id, number)).map_or_else(read, Ok),
    }
}

/// Sets the bytes the cache holds at most: pages are dropped at once when it holds more.
pub fn set_capacity(bytes: u64) {
    if bytes != cache().capacity() {
        cache().set_capacity(bytes);
    }
}

/// The bytes of the pages in the cache.
#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a size needs no exact count")]
pub fn weight() -> f64 {
    cache().weight() as f64
}

/// Whether `bytes` of pages take at most nine tenths of the cache, so that reading them all
/// through it keeps them there with room for some others.
pub fn fits(bytes: u64) -> bool {
    bytes <= cache().capacity() / 10 * 9
}

/// Whether the cache holds the page `number` of the file `id`.
#[cfg(test)]
pub fn is_cached(id: u64, number: u64) -> bool {
    cache().peek(&(id, number)).is_some()
}

/// How many pages were read from files, for the measurements of the tests.
#[cfg(test)]
pub static LOADS: AtomicU64 = AtomicU64::new(0);

/// The `len` bytes at `offset` in `file` and the CRC32 that follows them, once it is checked.
pub fn read_checked(file: &File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len + 4];
    file.read_exact_at(&mut bytes, offset)?;
    let sum = bytes.split_off(len);
    if sum != crc32fast::hash(&bytes).to_le_bytes() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the checksum of a page does not match"));
    }
    Ok(bytes)
}

/// Writes `bytes` and their CRC32.
pub fn write_checked(bytes: &[u8], out: &mut dyn io::Write) -> io::Result<()> {
    out.write_all(bytes)?;
    out.write_all(&crc32fast::hash(bytes).to_le_bytes())
}

/// The cache, at first of [`FIRST_BYTES`]; the memory monitor sizes it to the memory that is left.
fn cache() -> &'static Cache<(u64, u64), Page, Weight> {
    static CACHE: OnceLock<Cache<(u64, u64), Page, Weight>> = OnceLock::new();
    // About as many entries as pages of 4 kB fit, which is what most pages weigh; more fit later.
    CACHE.get_or_init(|| Cache::with_weighter(FIRST_PAGES, FIRST_BYTES, Weight))
}

/// The bytes of a page.
#[derive(Debug, Clone)]
struct Weight;

impl quick_cache::Weighter<(u64, u64), Page> for Weight {
    fn weight(&self, _: &(u64, u64), page: &Page) -> u64 {
        let bytes = match page {
            Page::F32(values) => values.len() * 4,
            Page::I8(values) => values.len(),
            Page::U8(values) => values.len(),
        };
        u64::try_from(bytes).unwrap_or(u64::MAX).max(1)
    }
}
