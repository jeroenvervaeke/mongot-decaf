//! How a similarity scores terms by their frequency (`SimScorer.explain`).

use super::{Explanation, narrow, part};
use crate::engine::{Statistics, bm25, stable_tfl};
use crate::java;

/// `BM25Scorer.explain`.
pub fn bm25(
    statistics: &Statistics,
    terms: &[(&str, usize)],
    (freq, explained): (f32, Explanation),
    length: f32,
    boost: f32,
) -> Explanation {
    let idf = |(_, doc_freq): &(&str, usize)| {
        let (count, total) = (to_double(*doc_freq as u64), to_double(statistics.doc_count));
        let details = vec![part(count, "n, number of documents containing term"), part(total, "N, total number of documents with field")];
        let idf = narrow((1.0 + (total - count + 0.5) / (count + 0.5)).ln());
        Explanation::hit(idf, "idf, computed as log(1 + (N - n + 0.5) / (n + 0.5)) from:", details)
    };
    let idf = summed(terms.iter().map(idf).collect(), "idf, sum of:");
    let average = statistics.average_length;
    let norm_inverse = 1.0 / (bm25::K1 * ((1.0 - bm25::B) + bm25::B * length / average));
    let approximate = if length > 39.0 { " (approximate)" } else { "" };
    let tf = Explanation::hit(
        1.0 - 1.0 / (1.0 + freq * norm_inverse),
        "tf, computed as freq / (freq + k1 * (1 - b + b * dl / avgdl)) from:",
        vec![
            explained,
            part(bm25::K1, "k1, term saturation parameter"),
            part(bm25::B, "b, length normalization parameter"),
            part(length, format!("dl, length of field{approximate}")),
            part(average, "avgdl, average length of field"),
        ],
    );
    let weight = boost * narrow(idf.value);
    let boost = (boost != 1.0).then(|| part(boost, "boost"));
    let description = format!("score(freq={}), computed as boost * idf * tf from:", java::number(freq));
    let details = boost.into_iter().chain([idf, tf]).collect();
    Explanation::hit(weight - weight / (1.0 + freq * norm_inverse), description, details)
}

/// `TflScorer.explain`.
pub fn stable_tfl(terms: &[(&str, usize)], (freq, explained): (f32, Explanation), length: f32, boost: f32) -> Explanation {
    let rarity = |(term, _): &(&str, usize)| {
        let term_length = stable_tfl::term_length(term);
        let (present, rarity) = stable_tfl::rarity(term_length, length);
        let parts = vec![
            part(stable_tfl::M, "m, multiplicative constant to term mismatch probability"),
            part(stable_tfl::C, "c, decaying constant for term length"),
            part(term_length, "tl, term length"),
            part(length, "dl, document length"),
        ];
        let description = "p, probability that the term appears in the doc, computed as 1 - (1 - m * 2 ^ (-c * tl)) ^ dl from:";
        let present = Explanation::hit(present, description, parts);
        Explanation::hit(rarity, "tr, term rarity, computed as log(1 + (1 - p + 0.05) / (p + 0.05)) from:", vec![present])
    };
    let frequency = Explanation::hit(
        1.0 - 1.0 / (1.0 + freq / stable_tfl::K1),
        "tf, computed as freq / (freq + k1)) from:",
        vec![explained, part(stable_tfl::K1, "k1, term saturation parameter")],
    );
    let rarity = summed(terms.iter().map(rarity).collect(), "tr, term rarity, computed as the sum of:");
    let weight = stable_tfl::weight(terms.iter().map(|(term, _)| *term), length, boost);
    let description = format!("score(freq={}), computed as boost * tr * tf from:", java::number(freq));
    Explanation::hit(stable_tfl::score(weight, freq), description, vec![part(boost, "boost"), frequency, rarity])
}

/// One explanation as is, several as their sum.
fn summed(mut parts: Vec<Explanation>, description: &str) -> Explanation {
    match parts.pop() {
        Some(only) if parts.is_empty() => only,
        last => {
            parts.extend(last);
            Explanation::hit(narrow(parts.iter().map(|part| part.value).sum()), description, parts)
        }
    }
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "document counts are far below 2^53")]
fn to_double(count: u64) -> f64 {
    count as f64
}
