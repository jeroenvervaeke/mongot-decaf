//! The words of the embedded dictionaries, each with a number, as automata of the `fst` crate. They
//! are read in place, so a dictionary takes no time to load. `resources/DumpDictionaries.java` wrote
//! their words from the dictionaries of the reference build.

use fst::raw::{Fst, Output};

/// A dictionary file, or no words when the file is none.
pub(crate) struct Words(Option<Fst<&'static [u8]>>);

/// A way into a dictionary along the characters of a text.
pub(crate) struct Walk<'a> {
    words: &'a Fst<&'static [u8]>,
    node: usize,
    output: Output,
}

impl Words {
    pub(crate) fn new(file: &'static [u8]) -> Self {
        Self(Fst::new(file).ok())
    }

    pub(crate) fn get(&self, word: impl AsRef<[u8]>) -> Option<usize> {
        usize::try_from(self.0.as_ref()?.get(word)?.value()).ok()
    }

    /// The words that `text` starts with, shortest first: how many characters each has and its number.
    pub(crate) fn prefixes(&self, text: impl IntoIterator<Item = char>) -> impl Iterator<Item = (usize, usize)> {
        let steps = text.into_iter().scan(self.walk(), |walk, c| {
            *walk = walk.take()?.step(c);
            walk.as_ref().map(Walk::number)
        });
        (1..).zip(steps).filter_map(|(length, number)| Some((length, number?)))
    }

    pub(crate) fn walk(&self) -> Option<Walk<'_>> {
        self.0.as_ref().map(|words| Walk { words, node: words.root().addr(), output: Output::zero() })
    }
}

impl Walk<'_> {
    /// Goes on with a character. `None` when no word continues with it.
    pub(crate) fn step(self, c: char) -> Option<Self> {
        c.encode_utf8(&mut [0; 4]).bytes().try_fold(self, |walk, byte| {
            let node = walk.words.node(walk.node);
            let transition = node.transition(node.find_input(byte)?);
            Some(Walk { node: transition.addr, output: walk.output.cat(transition.out), ..walk })
        })
    }

    /// The number of the word read so far, if it is one.
    pub(crate) fn number(&self) -> Option<usize> {
        let node = self.words.node(self.node);
        usize::try_from(self.output.cat(node.final_output()).value()).ok().filter(|_| node.is_final())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_at_the_start_of_a_text_are_found() {
        let mut builder = fst::MapBuilder::memory();
        builder.extend_iter([("ab", 7), ("abcé", 3), ("b", 1)]).unwrap();
        let words = Words::new(builder.into_inner().unwrap().leak());
        assert_eq!(words.prefixes("abcéd".chars()).collect::<Vec<_>>(), [(2, 7), (4, 3)]);
        assert_eq!((words.get("b"), words.get("abc")), (Some(1), None));
        assert_eq!(Words::new(b"no dictionary").get("b"), None);
    }

    /// Turns a file of `resources/DumpDictionaries.java`, `WORDS_IN`, into a dictionary file, `WORDS_OUT`.
    #[test]
    #[ignore = "needs files named by the environment"]
    fn write_a_dictionary() {
        let input = std::fs::read_to_string(std::env::var("WORDS_IN").unwrap()).unwrap();
        let mut builder = fst::MapBuilder::memory();
        for line in input.lines() {
            let (word, number) = line.split_once('\t').unwrap();
            let byte = |at: usize| u8::from_str_radix(word.get(at..at + 2).unwrap(), 16).unwrap();
            let word: Vec<u8> = (0..word.len()).step_by(2).map(byte).collect();
            builder.insert(word, number.parse().unwrap()).unwrap();
        }
        std::fs::write(std::env::var("WORDS_OUT").unwrap(), builder.into_inner().unwrap()).unwrap();
    }
}
