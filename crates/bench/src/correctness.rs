//! Compares the sampled replies of the two binaries of a pair, accepting any order or choice
//! among tied documents.

use bson::{Bson, Document};
use serde::{Deserialize, Serialize};

/// Scores within this relative distance count as tied.
const SCORE_TOLERANCE: f64 = 1e-5;

/// One sampled reply: its documents in order, and its meta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub seq: u64,
    pub class: String,
    pub hits: Vec<Hit>,
    pub meta: Option<Document>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    pub id: Bson,
    pub key: TieKey,
}

/// What decides whether two neighbouring documents are tied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TieKey {
    Sort(Bson),
    Score(f64),
    None,
}

/// How two replies to the same request differ.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Mismatch {
    #[error("{0} documents against {1}")]
    Count(usize, usize),
    #[error("different documents at rank {rank}: {a:?} against {b:?}")]
    Documents {
        rank: usize,
        a: Vec<Bson>,
        b: Vec<Bson>,
    },
    #[error("different count or facets: {a} against {b}")]
    Meta { a: String, b: String },
}

impl Hit {
    /// The id and tie key of a result document.
    pub fn of(document: &Document) -> Self {
        let key = if let Ok(sort) = document.get_document("$searchSortValues") {
            TieKey::Sort(Bson::Document(sort.clone()))
        } else if let Some(score) = ["$searchScore", "$vectorSearchScore", "score"]
            .iter()
            .find_map(|k| document.get_f64(k).ok())
        {
            TieKey::Score(score)
        } else {
            TieKey::None
        };
        Self {
            id: document.get("_id").cloned().unwrap_or(Bson::Null),
            key,
        }
    }
}

/// Compares two replies. Groups of tied documents must hold the same ids, except the last group,
/// cut off by the limit, which only needs the same size.
pub fn compare(a: &Sample, b: &Sample) -> Result<(), Mismatch> {
    if a.hits.len() != b.hits.len() {
        return Err(Mismatch::Count(a.hits.len(), b.hits.len()));
    }
    if a.meta != b.meta {
        return Err(Mismatch::Meta {
            a: format!("{:?}", a.meta),
            b: format!("{:?}", b.meta),
        });
    }
    let groups_a = tie_groups(&a.hits);
    let groups_b = tie_groups(&b.hits);
    let mut rank = 0;
    let last = groups_a.len().saturating_sub(1);
    for (i, (ga, gb)) in groups_a.iter().zip(&groups_b).enumerate() {
        let mut ids_a: Vec<&Bson> = ga.iter().map(|h| &h.id).collect();
        let mut ids_b: Vec<&Bson> = gb.iter().map(|h| &h.id).collect();
        ids_a.sort_by_key(|id| id.to_string());
        ids_b.sort_by_key(|id| id.to_string());
        let same = if i == last {
            ga.len() == gb.len()
        } else {
            ids_a == ids_b
        };
        if !same {
            return Err(Mismatch::Documents {
                rank,
                a: ids_a.into_iter().cloned().collect(),
                b: ids_b.into_iter().cloned().collect(),
            });
        }
        rank += ga.len();
    }
    if groups_a.len() != groups_b.len() {
        return Err(Mismatch::Documents {
            rank,
            a: Vec::new(),
            b: Vec::new(),
        });
    }
    Ok(())
}

fn tie_groups(hits: &[Hit]) -> Vec<&[Hit]> {
    let mut groups = Vec::new();
    let mut start = 0;
    for i in 1..=hits.len() {
        let split = match (hits.get(i - 1), hits.get(i)) {
            (Some(prev), Some(next)) => !tied(&prev.key, &next.key),
            _ => true,
        };
        if split {
            if let Some(group) = hits.get(start..i)
                && !group.is_empty()
            {
                groups.push(group);
            }
            start = i;
        }
    }
    groups
}

fn tied(a: &TieKey, b: &TieKey) -> bool {
    match (a, b) {
        (TieKey::Sort(x), TieKey::Sort(y)) => x == y,
        (TieKey::Score(x), TieKey::Score(y)) => {
            (x - y).abs() <= SCORE_TOLERANCE * x.abs().max(y.abs())
        }
        (TieKey::None, TieKey::None)
        | (TieKey::Sort(_), TieKey::Score(_) | TieKey::None)
        | (TieKey::Score(_), TieKey::Sort(_) | TieKey::None)
        | (TieKey::None, TieKey::Sort(_) | TieKey::Score(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn sample(hits: &[(i32, f64)]) -> Sample {
        Sample {
            seq: 0,
            class: "c".into(),
            hits: hits
                .iter()
                .map(|(id, score)| Hit::of(&doc! { "_id": *id, "$searchScore": *score }))
                .collect(),
            meta: None,
        }
    }

    #[test]
    fn equal_replies_match() {
        assert_eq!(
            compare(
                &sample(&[(1, 3.0), (2, 2.0)]),
                &sample(&[(1, 3.0), (2, 2.0)])
            ),
            Ok(())
        );
    }

    #[test]
    fn tied_documents_may_come_in_any_order() {
        let a = sample(&[(1, 3.0), (2, 2.0), (3, 2.0 + 1e-6), (4, 1.0)]);
        let b = sample(&[(1, 3.0), (3, 2.0), (2, 2.0), (4, 1.0)]);
        assert_eq!(compare(&a, &b), Ok(()));
    }

    #[test]
    fn any_tied_document_may_fill_the_cutoff() {
        let a = sample(&[(1, 3.0), (2, 1.0)]);
        let b = sample(&[(1, 3.0), (9, 1.0)]);
        assert_eq!(compare(&a, &b), Ok(()));
    }

    #[test]
    fn a_different_document_before_the_cutoff_is_a_mismatch() {
        let a = sample(&[(1, 3.0), (2, 2.0), (4, 1.0)]);
        let b = sample(&[(1, 3.0), (5, 2.0), (4, 1.0)]);
        assert!(matches!(
            compare(&a, &b),
            Err(Mismatch::Documents { rank: 1, .. })
        ));
    }

    #[test]
    fn counts_and_meta_must_be_equal() {
        assert_eq!(
            compare(&sample(&[(1, 1.0)]), &sample(&[])),
            Err(Mismatch::Count(1, 0))
        );
        let mut b = sample(&[(1, 1.0)]);
        b.meta = Some(doc! { "count": { "total": 1_i64 } });
        assert!(matches!(
            compare(&sample(&[(1, 1.0)]), &b),
            Err(Mismatch::Meta { .. })
        ));
    }

    #[test]
    fn sort_values_decide_ties_when_present() {
        let hit = |id: i32, v: i32| {
            Hit::of(&doc! { "_id": id, "$searchScore": 1.0, "$searchSortValues": { "_0": v } })
        };
        let a = Sample {
            seq: 0,
            class: "c".into(),
            hits: vec![hit(1, 5), hit(2, 5), hit(3, 6)],
            meta: None,
        };
        let b = Sample {
            seq: 0,
            class: "c".into(),
            hits: vec![hit(2, 5), hit(1, 5), hit(3, 6)],
            meta: None,
        };
        assert_eq!(compare(&a, &b), Ok(()));
    }
}
