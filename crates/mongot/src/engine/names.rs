//! How Lucene names the fields and the phrases of an index, which explain and error texts show.

use super::{Engine, FieldName};

impl Engine {
    /// The name of a string or autocomplete field in Lucene.
    pub fn lucene_field(&self, field: &FieldName) -> String {
        self.lucene_name(&field.path, unembedded_name(field))
    }

    /// The name of any Lucene field of a path, which says what embedded documents it is in.
    pub fn lucene_name(&self, path: &str, name: String) -> String {
        self.embedded_root(path).map_or(name.clone(), |root| format!("$embedded:{}/{root}/{name}", root.len()))
    }

    /// The class of Lucene's query for a phrase, and its text.
    /// `name` is the Lucene field of the phrase.
    pub fn phrase_text(name: &str, positions: &[(u32, Vec<String>)], slop: u32) -> (&'static str, String) {
        let single = positions.iter().all(|(_, terms)| terms.len() == 1);
        // A `PhraseQuery` is rewritten to start at position 0; a `MultiPhraseQuery` never shows
        // the gap before its first position.
        let (mut pieces, mut next) = (Vec::new(), positions.first().map_or(0, |first| first.0));
        for (position, terms) in positions {
            pieces.extend((next..*position).map(|_| "?".to_owned()));
            pieces.push(if let [term] = terms.as_slice() { term.clone() } else { format!("({})", terms.join(" ")) });
            next = position + 1;
        }
        let slop = if slop == 0 { String::new() } else { format!("~{slop}") };
        let text = format!("{name}:\"{}\"{slop}", pieces.join(" "));
        (if single { "PhraseQuery" } else { "MultiPhraseQuery" }, text)
    }

    /// What Lucene says about a phrase on a field without positions, when it gets to run one.
    pub fn phrase_without_positions(&self, field: &FieldName, positions: &[(u32, Vec<String>)], slop: u32) -> String {
        let (class, text) = Self::phrase_text(&self.lucene_field(field), positions, slop);
        format!("field \"{}\" was indexed without position data; cannot run {class} (phrase={text})", self.lucene_field(field))
    }
}

/// The name of a string or autocomplete field in Lucene, before what says which embedded
/// documents it is in.
pub fn unembedded_name(field: &FieldName) -> String {
    match &field.multi {
        None => format!("$type:string/{}", field.path),
        Some(_) if *field == FieldName::autocomplete(&field.path) => format!("$type:autocomplete/{}", field.path),
        Some(multi) => format!("$multi/{}.{multi}", field.path),
    }
}
