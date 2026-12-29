//! The positions of a term in its documents, as the distances between them in LEB128.

use super::field::{BLOCK, Term};
use super::window::at;

/// Reads the positions of a term, fastest for documents in ascending order.
pub struct Positions<'a> {
    term: Term<'a>,
    next: usize,
    /// The byte the positions of the posting `next` start at.
    offset: usize,
}

impl<'a> Positions<'a> {
    pub fn new(term: Term<'a>) -> Self {
        Self { term, next: 0, offset: 0 }
    }

    /// Visits the positions of the term in the document of a posting, in ascending order.
    pub fn read(&mut self, posting: usize, mut visit: impl FnMut(u32)) {
        if posting < self.next || posting / BLOCK > self.next / BLOCK || self.next == 0 {
            self.next = posting / BLOCK * BLOCK;
            self.offset = self.term.block_start(posting / BLOCK);
        }
        let encoded = self.term.encoded_positions();
        let mut bytes = encoded.get(self.offset..).unwrap_or_default();
        if self.next < posting {
            bytes = bytes.get(skip(bytes, self.term.freq_total(self.next..posting))..).unwrap_or_default();
        }
        let mut position = 0;
        for _ in 0..self.term.freq(posting) {
            position += read(&mut bytes);
            visit(position);
        }
        self.next = posting + 1;
        self.offset = encoded.len() - bytes.len();
    }
}

/// Appends a number in LEB128: seven bits per byte, the high bit set on all but the last byte.
pub fn write(bytes: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        bytes.push(u8::try_from(value & 0x7f).unwrap_or_default() | 0x80);
        value >>= 7;
    }
    bytes.push(u8::try_from(value).unwrap_or_default());
}

fn read(bytes: &mut &[u8]) -> u32 {
    let (mut value, mut shift) = (0, 0);
    while let Some((byte, rest)) = bytes.split_first() {
        *bytes = rest;
        value |= u32::from(byte & 0x7f) << shift;
        if *byte < 0x80 || shift == 28 {
            break;
        }
        shift += 7;
    }
    value
}

/// The number of bytes that the next `count` numbers take.
pub fn skip(bytes: &[u8], mut count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    // Eight bytes at a time: a byte below 0x80 ends a number.
    let (words, rest) = bytes.as_chunks::<8>();
    let mut len = 0;
    for word in words {
        let mut ends = !u64::from_le_bytes(*word) & 0x8080_8080_8080_8080;
        let found = at(ends.count_ones());
        if found >= count {
            (1..count).for_each(|_| ends &= ends - 1);
            return len + at(ends.trailing_zeros()) / 8 + 1;
        }
        count -= found;
        len += 8;
    }
    for byte in rest {
        if count == 0 {
            break;
        }
        count -= usize::from(*byte < 0x80);
        len += 1;
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case(0)]
    #[case(127)]
    #[case(128)]
    #[case(u32::MAX)]
    fn a_number_reads_back_as_it_was_written(#[case] number: u32) {
        let mut bytes = Vec::new();
        write(&mut bytes, number);
        write(&mut bytes, 5);
        let mut rest = bytes.as_slice();
        assert_eq!((read(&mut rest), rest), (number, [5].as_slice()));
        assert_eq!(skip(&bytes, 1), bytes.len() - 1);
    }

    /// Numbers of one and two bytes, so that they end at every place of the eight-byte words.
    #[rstest::rstest]
    #[case(0)]
    #[case(7)]
    #[case(8)]
    #[case(9)]
    #[case(21)]
    #[case(40)]
    #[case(41)]
    fn skipping_numbers_passes_exactly_their_bytes(#[case] count: usize) {
        let mut bytes = Vec::new();
        let mut ends = vec![0];
        for number in (0..40).map(|number| number * 37 % 300) {
            write(&mut bytes, number);
            ends.push(bytes.len());
        }
        assert_eq!(skip(&bytes, count), ends.get(count).copied().unwrap_or(bytes.len()));
    }
}
