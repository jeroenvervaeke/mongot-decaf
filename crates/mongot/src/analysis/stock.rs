//! The stock analyzers: the pipeline that Lucene 10.4 builds for each `lucene.*` name.

use super::filters::{Step, lowercase};
use super::morfologik::{self, POLISH, UKRAINIAN};
use super::tokenize;
use super::{Source, Token};
use super::{brazilian, chinese, cjk, greek, indic, indonesian, japanese, korean, rules, stem, stempel, thai};
use crate::definition::{CharFilter, Stemmer};

/// The character filters, the tokenizer and the steps of the stock analyzer `lucene.<name>`.
pub(crate) fn pipeline(name: &str) -> Option<(Vec<CharFilter>, Source, Vec<Step>)> {
    let rows = include_str!("../../resources/stock_analyzers.txt").lines().filter_map(|row| row.split_once(' '));
    let (name, steps) = rows.chain([("whitespace", ""), ("keyword", "")]).find(|(analyzer, _)| *analyzer == name)?;
    // `PersianAnalyzer` and `UkrainianMorfologikAnalyzer` read through a character filter.
    let char_filters = match name {
        "persian" => vec![CharFilter::Persian],
        "ukrainian" => vec![morfologik::ukrainian_char_filter()],
        _ => Vec::new(),
    };
    let source = match name {
        "simple" => Source::Stock(tokenize::letters),
        "thai" => Source::Stock(thai::tokenize),
        "cjk" | "chinese" | "japanese" | "korean" => Source::Whole(cjk::analyze),
        "smartcn" => Source::Whole(chinese::analyze),
        "kuromoji" => Source::Whole(japanese::analyze),
        "nori" => Source::Whole(korean::analyze),
        _ => {
            let tokenizer = tokenize::stock(name);
            Source::Defined(tokenizer.clone(), tokenize::pattern(&tokenizer))
        }
    };
    Some((char_filters, source, steps.split_whitespace().map(|step| self::step(step, name)).collect()))
}

fn step(step: &'static str, analyzer: &'static str) -> Step {
    match step {
        "lower" => Step::each(lowercase),
        // `IrishLowerCaseFilter` lowercases UTF-16 units, so not the letters beyond the basic plane.
        "lower_units" => {
            Step::each(|term| term.chars().map(|c| c.to_lowercase().next().filter(|_| c.len_utf16() == 1).unwrap_or(c)).collect())
        }
        _ if step.starts_with("stop") => Step::stop(stop_words(step.strip_prefix("stop:").unwrap_or(analyzer))),
        "width" => Step::each(cjk::width),
        "porter" => Step::stem(stem::porter),
        "stempel" => Step::stem(stempel::stem),
        "apostrophe" => Step::stem(|term| term.split(['\'', '\u{2019}']).next().unwrap_or_default().to_owned()),
        // `DutchAnalyzer`'s default stem overrides.
        "dutch_overrides" => Step::Terms(Box::new(|token| {
            let overridden = ["fiets", "bromfiets", "ei", "kind"].contains(&token.term.as_str());
            vec![Token { keyword: token.keyword || overridden, ..token.clone() }]
        })),
        "german_normalize" => Step::each(stem::german_normalize),
        "sorani_normalize" => Step::each(stem::sorani_normalize),
        "turkish_lower" => Step::each(stem::turkish_lowercase),
        "indic" => Step::each(indic::normalize),
        "bengali_normalize" => Step::each(indic::bengali_normalize),
        "greek" => Step::stem(greek::stem),
        "morfologik:polish" => morfologik::filter(&POLISH),
        "morfologik:ukrainian" => morfologik::filter(&UKRAINIAN),
        "brazilian" => Step::stem(brazilian::stem),
        "indonesian" => Step::stem(indonesian::stem),
        "snowball" => match bson::deserialize_from_bson::<Stemmer>(analyzer.into()) {
            Ok(stemmer) => Step::stem(stem::snowball(&stemmer)),
            Err(_) => Step::each(str::to_owned),
        },
        table => match table.strip_prefix("stem:") {
            Some(stemmer) => Step::stem(rules::table(stemmer)),
            None => Step::each(rules::table(table)),
        },
    }
}

/// The words of Lucene's stop word file for an analyzer. What follows a `|` is a comment.
pub(super) fn stop_words(name: &str) -> Vec<String> {
    let lines = rules::section(include_str!("../../resources/stop_words.txt"), name).map(|line| line.split('|').next().unwrap_or_default());
    lines.flat_map(str::split_whitespace).map(str::to_owned).collect()
}
