//! Pagination walks: `searchAfter` tokens differ between binaries, so each round fetches its own
//! in an untimed step before the warm-up.

use std::collections::{BTreeMap, BTreeSet};

use rand::seq::SliceRandom;

use super::RoundError;
use crate::client::{Command, Query, Target};
use crate::datasets::Dataset;
use crate::environment::Running;
use crate::generate::{Generator, Pools, Walk, Walks, deepest_page};
use crate::query::{GenSpec, QueryTemplate};
use crate::schedule::seed;
use crate::workload::{MixEntry, QueryBody, Workload};

/// Pool terms tried for walks.
const WALK_TERMS: usize = 100;

/// Fetches the tokens of every page the workload's mixes ask for. Workloads without
/// `searchAfter` get no walks.
pub(super) async fn build(
    running: &mut Running,
    target: &Target,
    workload: &Workload,
    pools: &Pools,
    dataset: &Dataset,
    pair: u32,
) -> Result<Walks, RoundError> {
    let entries: Vec<&MixEntry> = workload
        .mixes
        .values()
        .flatten()
        .filter(|e| search_template(e).and_then(deepest_page).is_some())
        .collect();
    let Some(entry) = entries.first() else {
        return Ok(Walks::default());
    };
    let mut pages = BTreeSet::new();
    for e in &entries {
        if let Some(template) = search_template(e) {
            collect_pages(template, &mut pages);
        }
    }
    let deepest = pages.last().copied().unwrap_or(1);
    let limit = entry.limit;
    let needed = u64::from(limit) * u64::try_from(deepest).unwrap_or(u64::MAX);
    let mut rng = seed(&workload.id, pair, "walks");
    let mut terms: Vec<&crate::generate::Term> = pools.terms.iter().collect();
    terms.shuffle(&mut rng);
    let template =
        search_template(entry).ok_or_else(|| RoundError::Walks("no search template".into()))?;
    let empty = Walks::default();
    let mut generator = Generator::new(pools, dataset, &empty);
    let mut walks = Vec::new();
    for term in terms
        .into_iter()
        .take(WALK_TERMS)
        .filter(|t| t.doc_freq > needed)
    {
        let query = generator.fill_for_term(template, &term.text, &mut rng)?;
        let tokens = walk(running, target, query, limit, &pages).await?;
        if tokens.len() == pages.len() {
            walks.push(Walk {
                term: term.text.clone(),
                tokens,
            });
        }
    }
    if walks.is_empty() {
        return Err(RoundError::Walks(format!(
            "no pool term has more than {needed} hits and every page"
        )));
    }
    Ok(Walks { walks })
}

/// Pages through one query and returns the token that starts each wanted page: the sequence
/// token of the last document of the page before it.
async fn walk(
    running: &mut Running,
    target: &Target,
    query: bson::Document,
    limit: u32,
    pages: &BTreeSet<usize>,
) -> Result<BTreeMap<usize, String>, RoundError> {
    let per_page = usize::try_from(limit).unwrap_or(usize::MAX);
    let deepest = pages.last().copied().unwrap_or(1);
    let wanted = per_page.saturating_mul(deepest.saturating_sub(1));
    let command = Command::Search {
        query,
        limit,
        sequence_tokens: true,
    };
    let fail = |e: crate::client::QueryError| RoundError::Walks(e.to_string());
    let (mut q, first) = Query::start(&mut running.client, target, &command)
        .await
        .map_err(fail)?;
    let mut documents = first.documents;
    let mut cursor = first.cursor_id;
    while documents.len() < wanted && cursor != 0 {
        let batch = q.get_more(cursor).await.map_err(fail)?;
        documents.extend(batch.documents);
        cursor = batch.cursor_id;
    }
    if let Err(e) = q.finish(cursor).await {
        tracing::debug!(error = %e, "walk killCursors failed");
    }
    let mut tokens = BTreeMap::new();
    for &page in pages {
        let last_of_previous = per_page
            .saturating_mul(page.saturating_sub(1))
            .checked_sub(1);
        let token = last_of_previous
            .and_then(|i| documents.get(i))
            .and_then(|d| d.get_str("$searchSequenceToken").ok());
        if let Some(token) = token {
            tokens.insert(page, token.to_owned());
        }
    }
    Ok(tokens)
}

fn search_template(entry: &MixEntry) -> Option<&QueryTemplate> {
    match &entry.body {
        QueryBody::Search(template) => Some(template),
        QueryBody::Vector(_) => None,
    }
}

fn collect_pages(template: &QueryTemplate, pages: &mut BTreeSet<usize>) {
    match template {
        QueryTemplate::Gen(GenSpec::SearchAfter { page }) => {
            pages.insert(*page);
        }
        QueryTemplate::Document(entries) => {
            for (_, t) in entries {
                collect_pages(t, pages);
            }
        }
        QueryTemplate::Array(items) => {
            for t in items {
                collect_pages(t, pages);
            }
        }
        QueryTemplate::Gen(_) | QueryTemplate::Scalar(_) | QueryTemplate::Dataset(_) => {}
    }
}
