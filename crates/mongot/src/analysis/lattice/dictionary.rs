//! The dictionary files of Lucene's Japanese and Korean tokenizers, read as Lucene wrote them. Only the words themselves
//! are converted, for `analysis/dictionary.rs`.

use crate::analysis::dictionary::Words;

/// The files of a tokenizer.
pub struct Lexicon {
    pub known: Dictionary,
    pub unknown: Unknown,
    pub costs: Costs,
}

/// The [`Lexicon`] in a directory of `resources`.
macro_rules! lexicon {
    ($directory:literal) => {{
        use crate::analysis::lattice::dictionary::{Costs, Dictionary, Lexicon, Unknown, file};
        Lexicon {
            known: Dictionary::new(
                file!($directory, "TokenInfoDictionary$targetMap.dat"),
                file!($directory, "TokenInfoDictionary$buffer.dat"),
                file!($directory, "words.fst"),
            ),
            unknown: Unknown::new(
                file!($directory, "UnknownDictionary$targetMap.dat"),
                file!($directory, "UnknownDictionary$buffer.dat"),
                file!($directory, "CharacterDefinition.dat"),
            ),
            costs: Costs::new(file!($directory, "ConnectionCosts.dat")),
        }
    }};
}

macro_rules! file {
    ($directory:literal, $name:literal) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/", $directory, "/", $name))
    };
}

pub(crate) use {file, lexicon};

/// The entries of a dictionary (`BinaryDictionary`): their records, and the records of each
/// source id, which is the number of a word or a character class.
pub struct Entries {
    records: &'static [u8],
    targets: Vec<usize>,
    offsets: Vec<usize>,
}

impl Entries {
    pub fn new(target_map: &'static [u8], entries: &'static [u8]) -> Self {
        let mut input = Input::new(target_map);
        let (count, sources) = (input.vint(), input.vint());
        let (mut targets, mut offsets, mut sum) = (Vec::with_capacity(count), Vec::with_capacity(sources), 0);
        for at in 0..count {
            let value = input.vint();
            if value & 1 == 1 {
                offsets.push(at);
            }
            sum += value >> 1;
            targets.push(sum);
        }
        offsets.push(count);
        let mut entries = Input::new(entries);
        entries.vint();
        Self { records: entries.bytes, targets, offsets }
    }

    /// The records of a source id.
    pub fn ids(&self, source: usize) -> &[usize] {
        let range = self.offsets.get(source).copied().zip(self.offsets.get(source + 1).copied());
        range.and_then(|(from, to)| self.targets.get(from..to)).unwrap_or_default()
    }

    pub fn byte(&self, at: usize) -> u8 {
        self.records.get(at).copied().unwrap_or(0)
    }

    /// A big-endian 16 bit value, which is also a UTF-16 unit of a string.
    pub fn short(&self, at: usize) -> u16 {
        u16::from_be_bytes([self.byte(at), self.byte(at + 1)])
    }

    pub fn string(&self, at: usize, length: usize) -> Vec<u16> {
        (0..length).map(|i| self.short(at + 2 * i)).collect()
    }
}

/// The dictionary of known words.
pub struct Dictionary {
    pub entries: Entries,
    pub(super) words: Words,
}

impl Dictionary {
    pub fn new(target_map: &'static [u8], entries: &'static [u8], words: &'static [u8]) -> Self {
        Self { entries: Entries::new(target_map, entries), words: Words::new(words) }
    }
}

/// The dictionary of unknown words, by character class (`UnknownDictionary` with its
/// `CharacterDefinition`).
pub struct Unknown {
    pub entries: Entries,
    classes: &'static [u8],
    flags: &'static [u8],
}

impl Unknown {
    pub fn new(target_map: &'static [u8], entries: &'static [u8], characters: &'static [u8]) -> Self {
        let (classes, flags) = Input::new(characters).bytes.split_at_checked(0x1_0000).unwrap_or_default();
        Self { entries: Entries::new(target_map, entries), classes, flags }
    }

    pub fn class(&self, unit: u16) -> u8 {
        self.classes.get(usize::from(unit)).copied().unwrap_or(0)
    }

    /// Whether an unknown word starts at this character even when a known word does.
    pub(super) fn invokes(&self, unit: u16) -> bool {
        self.flag(unit) & 1 != 0
    }

    /// Whether characters of this class form one unknown word together.
    pub fn groups(&self, unit: u16) -> bool {
        self.flag(unit) & 2 != 0
    }

    fn flag(&self, unit: u16) -> u8 {
        self.flags.get(usize::from(self.class(unit))).copied().unwrap_or(0)
    }
}

/// The cost of a word after another, by the right id of the first and the left id of the second.
pub struct Costs {
    forward: usize,
    costs: Vec<i16>,
}

impl Costs {
    pub fn new(file: &[u8]) -> Self {
        let mut input = Input::new(file);
        let (forward, backward) = (input.vint(), input.vint());
        let mut sum = 0_i64;
        let costs = (0..forward * backward).map(|_| {
            sum += input.zint();
            #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene narrows the sum to a short")]
            let cost = sum as i16;
            cost
        });
        Self { forward, costs: costs.collect() }
    }

    pub fn get(&self, right: u16, left: u16) -> i32 {
        let at = usize::from(left) * self.forward + usize::from(right);
        self.costs.get(at).copied().map_or(0, i32::from)
    }
}

/// A reader of Lucene's `DataInput` encoding, placed after the codec header of a file.
pub struct Input<'a> {
    pub bytes: &'a [u8],
}

impl<'a> Input<'a> {
    pub fn new(file: &'a [u8]) -> Self {
        let mut input = Self { bytes: file.get(4..).unwrap_or_default() };
        input.string();
        input.bytes = input.bytes.get(4..).unwrap_or_default();
        input
    }

    pub fn byte(&mut self) -> u8 {
        let (first, rest) = self.bytes.split_first().unwrap_or((&0, &[]));
        self.bytes = rest;
        *first
    }

    /// A variable-length integer: seven bits a byte, the lowest first.
    pub fn vint(&mut self) -> usize {
        let mut value = 0;
        for shift in (0..usize::BITS).step_by(7) {
            let byte = self.byte();
            value |= usize::from(byte & 0x7F) << shift;
            if byte < 0x80 {
                break;
            }
        }
        value
    }

    fn zint(&mut self) -> i64 {
        let value = i64::try_from(self.vint()).unwrap_or(0);
        (value >> 1) ^ -(value & 1)
    }

    pub fn string(&mut self) -> String {
        let length = self.vint();
        let (text, rest) = self.bytes.split_at_checked(length).unwrap_or_default();
        self.bytes = rest;
        String::from_utf8_lossy(text).into_owned()
    }
}
