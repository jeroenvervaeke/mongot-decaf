//! Lucene's Stempel stemmer for Polish: the Egothor patch-command tries of `stemmer_20000.tbl`,
//! read as Java wrote them.

use std::collections::HashMap;
use std::sync::LazyLock;

/// `StempelFilter` with `StempelStemmer`: the stem of a word of three or more UTF-16 units, and
/// shorter words and words that stem to nothing as they are.
pub(crate) fn stem(word: &str) -> String {
    let mut units: Vec<u16> = word.encode_utf16().collect();
    if units.len() < 3 {
        return word.to_owned();
    }
    let command = TABLE.last_on_path(&units);
    apply(&mut units, &command);
    if units.is_empty() { word.to_owned() } else { String::from_utf16_lossy(&units) }
}

static TABLE: LazyLock<MultiTrie> = LazyLock::new(|| {
    let table = Reader(include_bytes!("../../resources/stempel/stemmer_20000.tbl")).multi_trie();
    table.unwrap_or(MultiTrie { forward: true, tries: Vec::new() })
});

/// Egothor's `MultiTrie2`: each trie gives a part of the patch command of a word.
struct MultiTrie {
    forward: bool,
    tries: Vec<Trie>,
}

struct Trie {
    forward: bool,
    root: usize,
    commands: Vec<Vec<u16>>,
    rows: Vec<HashMap<u16, Cell>>,
}

/// What a row holds for a character: the command that ends there and the row to go on in.
struct Cell {
    command: Option<usize>,
    row: Option<usize>,
}

impl MultiTrie {
    /// `MultiTrie2.getLastOnPath`: the commands of the tries one after another, each looked up
    /// with the part of the word the commands before it leave.
    fn last_on_path(&self, word: &[u16]) -> Vec<u16> {
        let mut result = Vec::new();
        self.collect(word, &mut result);
        result
    }

    /// `None` where Java stops on an index out of bounds; `result` keeps what it had.
    fn collect(&self, word: &[u16], result: &mut Vec<u16>) -> Option<()> {
        let (mut key, mut last_key) = (word, word);
        let mut previous: Option<&[u16]> = None;
        let mut last_unit = u16::from(b' ');
        for trie in &self.tries {
            let command = trie.last_on_path(last_key)?;
            if command == [u16::from(b'*')] {
                return None;
            }
            let first = *command.first()?;
            if [b'-', b'D'].map(u16::from).contains(&last_unit) && last_unit == first {
                return None;
            }
            last_unit = *command.get(command.len().checked_sub(2)?)?;
            if first == u16::from(b'-') {
                if let Some(previous) = previous {
                    key = self.skip(key, length(previous)?)?;
                }
                key = self.skip(key, length(command)?)?;
            }
            previous = Some(command);
            result.extend(command);
            if !key.is_empty() {
                last_key = key;
            }
        }
        Some(())
    }

    fn skip<'a>(&self, key: &'a [u16], count: usize) -> Option<&'a [u16]> {
        if self.forward { key.get(count..) } else { key.get(..key.len().checked_sub(count)?) }
    }
}

impl Trie {
    /// `Trie.getLastOnPath`: the last command on the way through the trie along the word.
    fn last_on_path(&self, key: &[u16]) -> Option<&[u16]> {
        let mut units: Vec<&u16> = key.iter().collect();
        if !self.forward {
            units.reverse();
        }
        let end = units.pop()?;
        let mut row = self.rows.get(self.root)?;
        let mut last = None;
        for unit in units {
            let cell = row.get(unit);
            last = cell.and_then(|cell| cell.command).or(last);
            match cell.and_then(|cell| cell.row).and_then(|next| self.rows.get(next)) {
                Some(next) => row = next,
                None => return self.command(last),
            }
        }
        self.command(row.get(end).and_then(|cell| cell.command).or(last))
    }

    fn command(&self, index: Option<usize>) -> Option<&[u16]> {
        Some(self.commands.get(index?)?.as_slice())
    }
}

/// `MultiTrie2.lengthPP`: how many units of the word a command passes.
fn length(command: &[u16]) -> Option<usize> {
    let mut length = 0;
    for pair in command.chunks(2) {
        let (operation, parameter) = (char::from_u32(u32::from(*pair.first()?))?, *pair.get(1)?);
        length += match operation {
            '-' | 'D' => usize::from(parameter).wrapping_sub(usize::from(b'a')).wrapping_add(1),
            'R' => 1,
            _ => 0,
        };
    }
    Some(length)
}

/// `Diff.apply`: the patch command, a list of (operation, parameter) pairs that work from the
/// end of the word: `-` moves, `R` replaces, `D` deletes, `I` inserts. Like Java, a command
/// that leaves the word keeps what it changed until then.
fn apply(word: &mut Vec<u16>, command: &[u16]) {
    let Some(mut position) = isize::try_from(word.len()).ok().map(|length| length - 1) else { return };
    for pair in command.chunks_exact(2) {
        let &[operation, parameter] = pair else { return };
        let count = isize::from(parameter.cast_signed()) - isize::from(b'a') + 1;
        match char::from_u32(u32::from(operation)) {
            Some('-') => position = position - count + 1,
            Some('R') => match usize::try_from(position).ok().and_then(|at| word.get_mut(at)) {
                Some(unit) => *unit = parameter,
                None => return,
            },
            Some('D') => {
                let end = position;
                position -= count - 1;
                let (Ok(from), Ok(to)) = (usize::try_from(position), usize::try_from(end + 1)) else { return };
                if from > to || from > word.len() {
                    return;
                }
                word.drain(from..to.min(word.len()));
            }
            Some('I') => {
                position += 1;
                match usize::try_from(position) {
                    Ok(at) if at <= word.len() => word.insert(at, parameter),
                    _ => return,
                }
            }
            _ => {}
        }
        position -= 1;
    }
}

/// A Java `DataInput` over the table.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn multi_trie(mut self) -> Option<MultiTrie> {
        // The method name: tables built with `M` hold a `MultiTrie2`, which this one is.
        self.utf()?;
        let forward = self.take::<1>()? != [0];
        let _by = self.int()?;
        let tries = (0..self.int()?).map(|_| self.trie()).collect::<Option<_>>()?;
        Some(MultiTrie { forward, tries })
    }

    fn trie(&mut self) -> Option<Trie> {
        let forward = self.take::<1>()? != [0];
        let root = usize::try_from(self.int()?).ok()?;
        let commands = (0..self.int()?).map(|_| self.utf()).collect::<Option<_>>()?;
        let rows = (0..self.int()?).map(|_| self.row()).collect::<Option<_>>()?;
        Some(Trie { forward, root, commands, rows })
    }

    fn row(&mut self) -> Option<HashMap<u16, Cell>> {
        let cell = |reader: &mut Self| {
            let unit = u16::from_be_bytes(reader.take()?);
            let (command, _count, row, _skip) = (reader.int()?, reader.int()?, reader.int()?, reader.int()?);
            Some((unit, Cell { command: usize::try_from(command).ok(), row: usize::try_from(row).ok() }))
        };
        (0..self.int()?).map(|_| cell(self)).collect()
    }

    fn int(&mut self) -> Option<i32> {
        self.take().map(i32::from_be_bytes)
    }

    /// `readUTF`: the commands hold no character that Java's modified UTF-8 writes differently.
    fn utf(&mut self) -> Option<Vec<u16>> {
        let length = usize::from(u16::from_be_bytes(self.take()?));
        let (text, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(std::str::from_utf8(text).ok()?.encode_utf16().collect())
    }

    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (bytes, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*bytes)
    }
}

#[cfg(test)]
mod tests {
    /// Stems from Lucene's `StempelStemmer` with the same table.
    #[rstest::rstest]
    #[case("książki", "książek")]
    #[case("domami", "dom")]
    #[case("ab", "ab")]
    fn a_word_gets_the_stem_lucene_gives(#[case] word: &str, #[case] stem: &str) {
        assert_eq!(super::stem(word), stem);
    }
}
