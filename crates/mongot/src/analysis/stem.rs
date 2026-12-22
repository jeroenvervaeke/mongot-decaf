//! Stemmers that are algorithms of their own.

use tantivy_stemmers::algorithms as snowball;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use super::{dutch, german};
use crate::definition::Stemmer;

/// The stemmer of `tantivy-stemmers` for each Snowball stemmer of Lucene.
macro_rules! generated {
    ($stemmer:ident: $($lucene:ident $generated:ident)+) => {
        match $stemmer { $(Stemmer::$lucene => snowball::$generated,)+ }
    };
}

/// Lucene's Snowball stemmer with this name. The generated stemmers of `tantivy-stemmers` give
/// the same stems as Lucene 10.4's for 3000 to 6000 words of each language's Snowball vocabulary.
pub(crate) fn snowball(stemmer: &Stemmer) -> impl Fn(&str) -> String + Send + Sync + 'static {
    let stem: snowball::Algorithm = generated!(stemmer: Arabic arabic Armenian armenian_mkrtchyan Basque basque Catalan catalan Danish danish
        Dutch dutch English english_porter_2 Estonian estonian_freienthal Finnish finnish French french German german German2 german
        Hungarian hungarian Irish irish_gaelic Italian italian Lithuanian lithuanian_jocas Norwegian norwegian_bokmal Porter english_porter
        Portuguese portuguese Romanian romanian Russian russian Spanish spanish Swedish swedish Turkish turkish_cilden);
    let german = matches!(stemmer, Stemmer::German | Stemmer::German2);
    // The generated Arabic stemmer deletes punctuation, which Lucene's keeps.
    let arabic = matches!(stemmer, Stemmer::Arabic);
    let punctuation = move |c: char| arabic && "!\"%*,./:;?\\\u{60c}\u{61b}\u{61f}\u{66a}\u{66b}\u{66c}".contains(c);
    let dutch = matches!(stemmer, Stemmer::Dutch);
    move |term| match () {
        () if german => shielded(term, |_| false, german::stem),
        () if dutch => shielded(term, |_| false, dutch::stem),
        () => shielded(term, punctuation, |term| stem(term).into_owned()),
    }
}

/// `GermanNormalizationFilter`: umlauts lose their dots, `ß` is `ss`, and the `e` of `ae`, `oe` and
/// `ue` goes, unless the `u` follows a vowel or a `q`.
pub(crate) fn german_normalize(term: &str) -> String {
    let mut out = String::new();
    // Whether an `e` here would be the second letter of a written-out umlaut.
    let (mut after_vowel, mut umlaut) = (false, false);
    for c in term.chars() {
        let written_out = c == 'e' && umlaut;
        umlaut = matches!(c, 'a' | 'o') || c == 'u' && !after_vowel;
        after_vowel = matches!(c, 'a' | 'o' | 'u' | 'e' | 'i' | 'q' | 'y' | 'ä' | 'ö' | 'ü');
        match c {
            _ if written_out => {}
            'ä' => out.push('a'),
            'ö' => out.push('o'),
            'ü' => out.push('u'),
            'ß' => out.push_str("ss"),
            other => out.push(other),
        }
    }
    out
}

/// `SoraniNormalizationFilter`: one spelling for the letters Sorani shares with Arabic and
/// Persian. It goes through the term once and deletes as it goes, so that what counts as the
/// first and the last letter depends on what was deleted before.
pub(crate) fn sorani_normalize(term: &str) -> String {
    let mut letters: Vec<char> = term.chars().collect();
    let mut at = 0;
    while let Some(letter) = letters.get(at).copied() {
        let replacement = match letter {
            'ي' | 'ى' => Some('ی'),
            'ك' => Some('ک'),
            'ه' if at + 1 == letters.len() => Some('ە'),
            'ة' => Some('ە'),
            'ھ' => Some('ه'),
            'ر' if at == 0 => Some('ڕ'),
            'ڒ' => Some('ڕ'),
            _ => None,
        };
        // Tatweel, the short vowel marks and every format character of the basic plane go.
        let deleted = matches!(letter, 'ـ' | '\u{64b}'..='\u{652}')
            || letter.general_category() == GeneralCategory::Format && letter.len_utf16() == 1;
        if letter == '\u{200c}' && at > 0 && letters.get(at - 1) == Some(&'ه') {
            letters.splice(at - 1..at, ['ە']);
        }
        match replacement {
            Some(replacement) => letters.splice(at..=at, [replacement]).for_each(drop),
            None if deleted => drop(letters.remove(at)),
            None => {}
        }
        at += usize::from(!deleted);
    }
    letters.into_iter().collect()
}

/// Lucene's `PorterStemmer`, which is Martin Porter's own revision of his algorithm. It differs
/// from the Snowball stemmer called Porter.
pub(crate) fn porter(term: &str) -> String {
    // Lucene does not lowercase: a capital is a consonant that no ending holds. The crate does
    // lowercase, so the characters that lowercasing would change are kept from it.
    let stemmer = nltk_porter::PorterStemmer::new(nltk_porter::Mode::Martin);
    shielded(term, |c| !c.to_lowercase().eq([c]), |term| stemmer.stem(term))
}

/// `stem` of the term, for a stemmer that is not Lucene's own. Lucene's count a character
/// beyond the basic plane as two units that are no letters, and some of the stemmers here
/// change characters that Lucene's leave alone. Each such unit goes through the stemmer as a
/// stand-in from the private use area, which no stemmer knows.
fn shielded(term: &str, changed: impl Fn(char) -> bool, stem: impl Fn(&str) -> String) -> String {
    let mut free = ('\u{e000}'..='\u{f8ff}').filter(|c| !term.contains(*c));
    let mut hidden: Vec<(char, String)> = Vec::new();
    for c in term.chars().filter(|c| c.len_utf16() == 2 || changed(*c)) {
        if !hidden.iter().any(|(known, _)| *known == c) {
            hidden.push((c, free.by_ref().take(c.len_utf16()).collect()));
        }
    }
    if hidden.is_empty() {
        return stem(term);
    }
    let shown = hidden.iter().fold(term.to_owned(), |text, (c, stand_in)| text.replace(*c, stand_in));
    hidden.iter().fold(stem(&shown), |text, (c, stand_in)| text.replace(stand_in.as_str(), c.encode_utf8(&mut [0; 4])))
}

/// `TurkishLowerCaseFilter`: `I` is the capital of the dotless `ı`, and with a dot above it
/// behind it, the capital of `i`.
pub(crate) fn turkish_lowercase(term: &str) -> String {
    let mark = |c: char| c.general_category() == GeneralCategory::NonspacingMark;
    let letters: Vec<char> = term.chars().collect();
    let mut lowered = String::with_capacity(term.len());
    let mut behind_i = false;
    for (at, letter) in letters.iter().copied().enumerate() {
        behind_i = letter == 'I' || behind_i && mark(letter);
        let dotted = || letters.iter().skip(at + 1).take_while(|c| mark(**c)).any(|c| *c == '\u{307}');
        match letter {
            '\u{307}' if behind_i => {}
            'I' if dotted() => lowered.push('i'),
            'I' => {
                lowered.push('ı');
                behind_i = false;
            }
            other => lowered.extend(other.to_lowercase().next()),
        }
    }
    lowered
}
