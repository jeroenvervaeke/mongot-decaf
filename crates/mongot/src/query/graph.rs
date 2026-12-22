//! The query of a token stream that is a graph: one with a token over more than one position, as
//! shingles and the concatenations of `wordDelimiterGraph` are (`QueryBuilder.analyzeGraphBoolean`
//! and `analyzeGraphPhrase` over `GraphTokenStreamFiniteStrings`).

use std::collections::BTreeSet;

use crate::analysis::Token;
use crate::engine::{DocFreq, FieldName, Occur, Query, max_clauses};

/// Whether Lucene reads `tokens` as a graph.
pub fn is_graph(tokens: &[Token]) -> bool {
    tokens.len() > 1 && tokens.iter().any(|token| token.position_length > 1)
}

/// `analyzeGraphBoolean`: for each stretch between the positions that every reading passes, its
/// terms as one, or, where readings part, any reading with all of its terms.
pub fn boolean(field: &FieldName, tokens: &[Token], occur: Occur) -> Query {
    let graph = Graph::new(tokens);
    let mut start = 0;
    let mut clauses = Vec::new();
    for end in graph.articulation_points().into_iter().chain([graph.accept]) {
        let stretch = if graph.parts(start) {
            let all =
                |reading: Vec<&Token>| Query::compose(reading.iter().map(|token| Query::term(field, &token.term)).collect(), Occur::Must);
            Query::compose(graph.readings(start, end).into_iter().map(all).collect(), Occur::Should)
        } else {
            let terms = graph.edges_from(start).map(|edge| tokens.get(edge.token).map(|token| token.term.clone()).unwrap_or_default());
            Query::Terms(field.clone(), terms.collect(), DocFreq(None))
        };
        clauses.push(stretch);
        start = end;
    }
    Query::compose(clauses, occur)
}

/// `analyzeGraphPhrase`: any of the phrases the graph can be read as.
pub fn phrase(field: &FieldName, tokens: &[Token], slop: u32) -> Query {
    let graph = Graph::new(tokens);
    let linear = |reading: Vec<&Token>| reading.into_iter().map(|token| Token { position_length: 1, ..token.clone() }).collect::<Vec<_>>();
    let phrases = graph.readings(0, graph.accept).into_iter().filter_map(|reading| super::builder::phrase(field, &linear(reading), slop));
    Query::compose(phrases.collect(), Occur::Should)
}

/// A token from position `from` to position `to`.
#[derive(Clone, Copy)]
struct Edge {
    from: usize,
    to: usize,
    token: usize,
}

/// The positions of a stream as states and its tokens as edges, without the states that do not
/// lie on a way from the first state to the last.
struct Graph {
    edges: Vec<Edge>,
    accept: usize,
    /// The tokens, with a stacked token at the increment of the token it is stacked on.
    tokens: Vec<Token>,
}

impl Graph {
    /// `GraphTokenStreamFiniteStrings.build`: a gap is added to the token after it.
    fn new(stream: &[Token]) -> Self {
        let (mut position, mut gap, mut previous, mut started) = (0, 0, 1, false);
        let (mut edges, mut accept, mut tokens) = (Vec::new(), 0, Vec::new());
        for (index, token) in stream.iter().enumerate() {
            if token.position_increment == 0 {
                position -= gap.min(position);
            } else {
                position += usize::from(std::mem::replace(&mut started, true));
                gap = usize::try_from(token.position_increment - 1).unwrap_or(0);
                previous = token.position_increment;
            }
            let to = position + usize::try_from(token.position_length.max(1)).unwrap_or(1) + gap;
            accept = accept.max(to);
            edges.push(Edge { from: position, to, token: index });
            position += gap;
            tokens.push(Token { position_increment: previous, ..token.clone() });
        }
        let reached = reach(&edges, 0, |edge| (edge.from, edge.to));
        let leads = reach(&edges, accept, |edge| (edge.to, edge.from));
        edges.retain(|edge| reached.contains(&edge.from) && leads.contains(&edge.to));
        Self { edges, accept, tokens }
    }

    fn edges_from(&self, state: usize) -> impl Iterator<Item = &Edge> {
        self.edges.iter().filter(move |edge| edge.from == state)
    }

    /// `hasSidePath`: whether readings part at `state`.
    fn parts(&self, state: usize) -> bool {
        self.edges_from(state).map(|edge| edge.to).collect::<BTreeSet<_>>().len() > 1
    }

    /// `getFiniteStrings`: the readings from `start` to `end`, in the order of their tokens. One
    /// more than a query may have clauses is enough for the query to be refused.
    fn readings(&self, start: usize, end: usize) -> Vec<Vec<&Token>> {
        let mut readings = Vec::new();
        let mut open: Vec<(usize, Vec<&Token>)> = vec![(start, Vec::new())];
        while let Some((state, reading)) = open.pop() {
            if state == end {
                readings.push(reading);
                if readings.len() > max_clauses() {
                    break;
                }
                continue;
            }
            let next =
                self.edges_from(state).filter_map(|edge| Some((edge.to, [reading.as_slice(), &[self.tokens.get(edge.token)?]].concat())));
            open.extend(next.collect::<Vec<_>>().into_iter().rev());
        }
        readings
    }

    /// `articulationPoints`: the states other than the first and the last that every reading
    /// passes, in order (Tarjan's cut vertices of the graph without directions).
    fn articulation_points(&self) -> Vec<usize> {
        let mut neighbours = vec![Vec::new(); self.accept + 1];
        for edge in &self.edges {
            neighbours.get_mut(edge.from).into_iter().for_each(|out| out.push(edge.to));
            neighbours.get_mut(edge.to).into_iter().for_each(|back| back.push(edge.from));
        }
        let mut depth: Vec<Option<usize>> = vec![None; neighbours.len()];
        let mut low = vec![0; neighbours.len()];
        let mut points = BTreeSet::new();
        // A state, its parent and how many of its neighbours were looked at.
        let mut stack = vec![(0, None, 0)];
        depth.first_mut().into_iter().for_each(|first| *first = Some(0));
        while let Some((state, parent, seen)) = stack.pop() {
            let own = depth.get(state).copied().flatten().unwrap_or(0);
            if let Some(&next) = neighbours.get(state).and_then(|all| all.get(seen)) {
                stack.push((state, parent, seen + 1));
                match depth.get(next).copied().flatten() {
                    None => {
                        depth.get_mut(next).into_iter().for_each(|d| *d = Some(own + 1));
                        low.get_mut(next).into_iter().for_each(|l| *l = own + 1);
                        stack.push((next, Some(state), 0));
                    }
                    Some(other) if Some(next) != parent => low.get_mut(state).into_iter().for_each(|l| *l = (*l).min(other)),
                    Some(_) => {}
                }
                continue;
            }
            if let Some(parent) = parent {
                let own_low = low.get(state).copied().unwrap_or(0);
                let parent_depth = depth.get(parent).copied().flatten().unwrap_or(0);
                if own_low >= parent_depth && parent != 0 {
                    points.insert(parent);
                }
                low.get_mut(parent).into_iter().for_each(|l| *l = (*l).min(own_low));
            }
        }
        points.into_iter().collect()
    }
}

/// The states that `from` leads to over `edges`, each edge read as `step` says.
fn reach(edges: &[Edge], from: usize, step: impl Fn(&Edge) -> (usize, usize)) -> BTreeSet<usize> {
    let mut reached = BTreeSet::from([from]);
    let mut open = vec![from];
    while let Some(state) = open.pop() {
        for (_, to) in edges.iter().map(&step).filter(|(at, _)| *at == state) {
            if reached.insert(to) {
                open.push(to);
            }
        }
    }
    reached
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// `term|increment|length` per token, as Lucene's filters wrote them.
    fn tokens(stream: &str) -> Vec<Token> {
        let token = |text: &str| {
            let mut parts = text.split('|');
            let term = parts.next().unwrap_or_default().replace('_', " ");
            let mut number = || parts.next().and_then(|n| n.parse().ok()).unwrap_or(1);
            Token { term, position_increment: number(), position_length: number(), ..Token::default() }
        };
        stream.split_whitespace().map(token).collect()
    }

    fn shown(query: &Query) -> String {
        match query {
            Query::Terms(_, terms, _) if terms.len() == 1 => terms.concat(),
            Query::Terms(_, terms, _) => format!("Synonym({})", terms.join(" ")),
            Query::Boolean(clauses) => {
                let clause = |(occur, query): &(Occur, Query)| format!("{}{}", if *occur == Occur::Must { "+" } else { "" }, shown(query));
                format!("({})", clauses.iter().map(clause).collect::<Vec<_>>().join(" "))
            }
            Query::Phrase(_, positions, slop) => {
                let terms: Vec<String> = positions.iter().map(|(at, terms)| format!("{at}:{}", terms.join("/"))).collect();
                format!("\"{}\"~{slop}", terms.join(" "))
            }
            other => format!("{other:?}"),
        }
    }

    /// The streams and queries of Lucene 10.4's filters and `QueryBuilder`.
    #[rstest]
    #[case::shingles("quick_brown|1|1 quick_brown_fox|0|2 brown_fox|1|1", "((+quick brown +brown fox) quick brown fox)")]
    #[case::concatenation("wifi|1|2 wi|0|1 fi|1|1 net|1|1", "((wifi (+wi +fi)) net)")]
    #[case::original_first("Wi-Fi|1|2 WiFi|0|2 Wi|0|1 Fi|1|1", "(Wi-Fi WiFi (+Wi +Fi))")]
    #[case::grams_in_shingles("a_b|1|1 a_b_c|0|2 b_c|1|1 b_c_d|0|2 c_d|1|1", "((+a b +b c +c d) (+a b +b c d) (+a b c +c d))")]
    fn a_graph_is_read_as_lucene_reads_it(#[case] stream: &str, #[case] expected: &str) {
        let tokens = tokens(stream);
        assert!(is_graph(&tokens));
        let query = boolean(&FieldName::path("f"), &tokens, Occur::Should);
        assert_eq!(shown(&query), expected);
    }

    #[test]
    fn a_stretch_that_every_reading_passes_is_its_own_clause() {
        let tokens = tokens("wifi|1|2 wi|0|1 fi|1|1 net|1|1");
        assert_eq!(Graph::new(&tokens).articulation_points(), vec![2]);
        assert_eq!(shown(&boolean(&FieldName::path("f"), &tokens, Occur::Must)), "(+(wifi (+wi +fi)) +net)");
    }

    #[test]
    fn a_phrase_is_any_of_the_readings() {
        let tokens = tokens("wifi|1|2 wi|0|1 fi|1|1 net|1|1");
        assert_eq!(shown(&phrase(&FieldName::path("f"), &tokens, 1)), "(\"1:wifi 2:net\"~1 \"1:wi 2:fi 3:net\"~1)");
    }

    #[test]
    fn the_readings_stop_one_past_the_most_clauses() {
        let words = (0..40).map(|n| format!("w{n}|1|1 w{n}_x|0|2")).collect::<Vec<_>>().join(" ");
        let graph = Graph::new(&tokens(&words));
        assert_eq!(graph.readings(0, graph.accept).len(), max_clauses() + 1);
    }
}
