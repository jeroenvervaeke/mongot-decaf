//! Tests of the values of vectors in files.

use super::*;

/// Rows of 256 bytes, 16 to a page.
const WIDTH: usize = 64;

fn vectors(rows: usize) -> Vectors<f32> {
    let mut vectors = Vectors::new(WIDTH);
    (0..rows).for_each(|row| vectors.push(&values(row)));
    vectors
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "small test numbers")]
fn values(row: usize) -> Vec<f32> {
    (0..WIDTH).map(|place| row as f32 * place as f32).collect()
}

/// A chunk file of the rows from `from` up to `to`, with `spoil` applied to its bytes.
fn chunk(vectors: &Vectors<f32>, (from, to): (usize, usize), spoil: impl Fn(&mut Vec<u8>)) -> Arc<ChunkFile> {
    let mut bytes = b"header".to_vec();
    vectors.write_rows(from, to, &mut bytes).unwrap();
    assert_eq!(bytes.len() as u64 - 6, body_bytes::<f32>(WIDTH, to - from));
    spoil(&mut bytes);
    ChunkFile::new(temporary_file(&bytes), 6, WIDTH, to - from)
}

/// An open file with `bytes`, without a name.
fn temporary_file(bytes: &[u8]) -> File {
    // The folder goes when this returns; the open file stays readable.
    let path = crate::scratch::Scratch::new("stored");
    std::fs::write(&path, bytes).unwrap();
    File::open(&path).unwrap()
}

fn rows(vectors: &Vectors<f32>) -> Vec<Vec<f32>> {
    (0..vectors.len()).map(|row| vectors.row(row).to_vec()).collect()
}

#[test]
fn rows_read_back_from_their_files_and_take_new_ones_after_them() {
    let all = vectors(1_300);
    let mut restored = Vectors::<f32>::new(WIDTH);
    restored.push_file(&chunk(&all, (0, 700), |_| ()));
    restored.push_file(&chunk(&all, (700, 1_200), |_| ()));
    assert_eq!(restored.in_memory(), 0);
    (1_200..1_300).for_each(|row| restored.push(&values(row)));
    assert_eq!(rows(&restored), rows(&all));
    // The last block was read into memory to take the new rows; the others stay in files.
    assert_eq!(restored.in_memory(), (1_300 - 2 * BLOCK) * WIDTH * 4);
}

#[test]
fn whole_blocks_in_files_leave_memory_and_read_the_same() {
    let mut live = vectors(1_300);
    let files = [(0, chunk(&live, (0, 600), |_| ())), (600, chunk(&live, (600, 1_100), |_| ()))];
    let before = rows(&live);
    let snapshot = live.clone();
    live.offload(&files);
    assert_eq!(live.in_memory(), (1_300 - 2 * BLOCK) * WIDTH * 4);
    assert_eq!(rows(&live), before);
    assert_eq!(rows(&snapshot), before);
    assert_eq!(snapshot.in_memory(), 1_300 * WIDTH * 4);
}

#[test]
fn rows_written_again_from_files_leave_the_cache_as_it_is() {
    let all = vectors(100);
    let (mut restored, file) = (Vectors::<f32>::new(WIDTH), chunk(&all, (0, 100), |_| ()));
    restored.push_file(&file);
    let mut bytes = b"header".to_vec();
    restored.write_rows(0, 100, &mut bytes).unwrap();
    assert!((0..7).all(|page| !pages::is_cached(file.id, page)));
    assert_eq!(&*restored.row(3), values(3).as_slice());
    assert!(pages::is_cached(file.id, 0));
    let mut again = Vectors::<f32>::new(WIDTH);
    let file = temporary_file(&bytes);
    again.push_file(&ChunkFile::new(file, 6, WIDTH, 100));
    assert_eq!(rows(&again), rows(&all));
}

#[test]
fn rows_of_a_damaged_page_in_the_last_block_stay_lost_and_the_rows_after_them_in_place() {
    let all = vectors(40);
    let mut restored = Vectors::<f32>::new(WIDTH);
    restored.push_file(&chunk(&all, (0, 40), |bytes| bytes[6 + 1] ^= 1));
    restored.push(&values(40));
    assert!(!restored.is_readable(3));
    assert_eq!(restored.row(3).len(), 0);
    assert_eq!(&*restored.row(20), values(20).as_slice());
    assert_eq!(&*restored.row(40), values(40).as_slice());
}

#[test]
fn a_copy_of_a_lost_row_is_lost_and_a_damaged_page_is_never_written_again() {
    let all = vectors(40);
    let mut restored = Vectors::<f32>::new(WIDTH);
    restored.push_file(&chunk(&all, (0, 40), |bytes| bytes[6 + 1] ^= 1));
    let error = restored.write_rows(0, 40, &mut Vec::new()).unwrap_err();
    assert!(error.get_ref().is_some_and(|inner| inner.is::<Damaged>()), "{error}");
    let mut copy = Vectors::<f32>::new(WIDTH);
    (0..40).for_each(|row| copy.push(&restored.row_to_copy(row)));
    assert_eq!((0..40).filter(|row| !copy.is_readable(*row)).collect::<Vec<_>>(), (0..16).collect::<Vec<_>>());
    assert_eq!(&*copy.row(20), values(20).as_slice());
    assert!(copy.write_rows(0, 40, &mut Vec::new()).is_err());
    assert!(copy.write_rows(16, 40, &mut Vec::new()).is_ok());
    assert!(serde_json::to_vec(&copy).is_err());
}

#[test]
fn a_damaged_page_gives_no_values_and_the_others_still_read() {
    let all = vectors(40);
    let mut restored = Vectors::<f32>::new(WIDTH);
    // The second page starts after 16 rows and a checksum.
    restored.push_file(&chunk(&all, (0, 40), |bytes| bytes[6 + 16 * WIDTH * 4 + 4 + 1] ^= 1));
    assert_eq!(restored.row(20).len(), 0);
    assert_eq!(&*restored.row(3), values(3).as_slice());
    assert_eq!(&*restored.row(35), values(35).as_slice());
}

#[test]
fn a_scan_gives_the_accepted_rows_in_files_and_in_memory_in_order() {
    let all = vectors(1_300);
    let mut restored = Vectors::<f32>::new(WIDTH);
    restored.push_file(&chunk(&all, (0, 700), |_| ()));
    restored.push_file(&chunk(&all, (700, 1_200), |_| ()));
    (1_200..1_300).for_each(|row| restored.push(&values(row)));
    let mut seen = Vec::new();
    restored.scan(3..1_290, |row| row % 2 == 0, |row, values| seen.push((row, values.to_vec())));
    let expected: Vec<_> = (3..1_290).filter(|row| row % 2 == 0).map(|row| (row, values(row))).collect();
    assert_eq!(seen, expected);
}

#[rstest::rstest]
fn a_scan_of_a_file_leaves_out_the_rows_of_a_damaged_page(#[values(Through::Cache, Through::Runs)] through: Through) {
    // More pages than a run, and the second page damaged.
    let all = vectors(2_000);
    let file = chunk(&all, (0, 2_000), |bytes| bytes[6 + 16 * WIDTH * 4 + 4 + 1] ^= 1);
    let mut seen = Vec::new();
    file.scan::<f32>(5..1_990, through, |row| row % 3 != 0, |row, values| seen.push((row, values.to_vec())));
    let expected: Vec<_> = (5..1_990).filter(|row| row % 3 != 0 && !(16..32).contains(row)).map(|row| (row, values(row))).collect();
    assert_eq!(seen, expected);
}

/// More rows than one run of pages, the last page partly filled.
#[test]
fn every_row_of_a_file_is_mapped_in_order_and_a_damaged_page_fails() {
    let all = vectors(RUN_PAGES * 16 + 37);
    let file = chunk(&all, (0, all.len()), |_| ());
    let mapped = |file: &ChunkFile| {
        let mut mapped = Vec::new();
        file.map_rows(<[f32]>::to_vec, |row| {
            mapped.push(row);
            Ok(())
        })
        .map(|()| mapped)
    };
    assert_eq!(mapped(&file).unwrap(), rows(&all));
    // A page of the second run.
    let damaged = chunk(&all, (0, all.len()), |bytes| bytes[6 + (RUN_PAGES + 1) * (16 * WIDTH * 4 + 4) + 1] ^= 1);
    assert!(mapped(&damaged).is_err());
}
