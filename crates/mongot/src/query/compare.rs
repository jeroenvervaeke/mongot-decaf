//! A development aid: runs queries on random indexes, to compare them with the real mongot classes.

use bson::{Bson, Document, doc};

use crate::analysis::Analyzer;
use crate::bsonx::Context;
use crate::engine::vector::Schema;
use crate::engine::{Engine, SynonymMapping, Synonyms};
use crate::features::explain::{self, Verbosity};
use crate::features::{Execution, RowOptions, SearchQuery};
use crate::model::{Detail, SynonymStatus};

/// Reads lines of `{definition, docs, synonyms, queries}` from `COMPARE_IN` and writes to
/// `COMPARE_OUT`, a line for each, what every query finds: `_id:score` with the bits of the score.
#[test]
#[ignore = "needs files named by the environment"]
fn run_queries() {
    let input = std::fs::read_to_string(std::env::var("COMPARE_IN").unwrap()).unwrap();
    let lines: Vec<String> = input.lines().map(|line| answer(&serde_json::from_str(line).unwrap())).collect();
    std::fs::write(std::env::var("COMPARE_OUT").unwrap(), lines.join("\n") + "\n").unwrap();
}

/// Reads lines of `{definition, batches, synonyms, commands}` and writes what every command answers: the
/// whole reply of a `search` on an index with a segment for each batch.
#[test]
#[ignore = "needs files named by the environment"]
fn run_commands() {
    // The reference's harness indexes with one writer and commits each batch into a segment.
    crate::engine::load::INDEXING_THREADS.get_or_init(|| 1);
    let input = std::fs::read_to_string(std::env::var("COMPARE_IN").unwrap()).unwrap();
    let lines: Vec<String> = input.lines().map(|line| replies(&serde_json::from_str(line).unwrap())).collect();
    std::fs::write(std::env::var("COMPARE_OUT").unwrap(), lines.join("\n") + "\n").unwrap();
}

fn replies(input: &serde_json::Value) -> String {
    let input: Document = Bson::try_from(input.clone()).unwrap().as_document().unwrap().clone();
    let mut engine = engine(&input);
    for batch in documents(&input, "batches") {
        batch.get_array("deletes").into_iter().flatten().for_each(|id| engine.delete(id));
        let documents = documents(&batch, "docs");
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
    }
    let answer = |command: &Document| {
        let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reply(&engine, command)))
            .unwrap_or_else(|_panic| Err("PANIC".to_owned()));
        found.unwrap_or_else(|e| format!("ERR {e}").into()).into_canonical_extjson()
    };
    serde_json::json!({"r": documents(&input, "commands").iter().map(answer).collect::<Vec<_>>()}).to_string()
}

/// The answer to a `search`, with the rows of the metadata cursor when it is `intermediate`, or to a
/// `planShardedSearch`. A `page` starts at the sequence token of a row of the same query.
fn reply(engine: &Engine, command: &Document) -> Result<Bson, String> {
    let query = command.get_document("query").unwrap();
    if let Ok(sharded_sort) = command.get_i32("plan") {
        let plan = doc! {"$db": "test", "planShardedSearch": "t", "query": query, "searchFeatures": {"shardedSort": sharded_sort}};
        return crate::search::plan::run(&plan).map(Bson::from).map_err(|e| e.to_string());
    }
    if let Ok(page) = command.get_document("page") {
        let mut first = command.clone();
        first.remove("page");
        first.remove("intermediate");
        first.extend(doc! {"tokens": true, "batchSize": 1000, "batches": 1});
        let found = reply(engine, &first)?;
        let rows = found.as_document().unwrap().get_array("batches").unwrap()[0].as_array().unwrap();
        if rows.is_empty() {
            return Err("no rows".to_owned());
        }
        let row = rows[usize::try_from(page.get_i32("row").unwrap()).unwrap() % rows.len()].as_document().unwrap();
        let (mut next, mut query) = (command.clone(), query.clone());
        query.insert(page.get_str("to").unwrap(), row.get("$searchSequenceToken").unwrap());
        next.remove("page");
        next.insert("query", query);
        return reply(engine, &next);
    }
    let query = SearchQuery::parse(query).map_err(|e| e.to_string())?;
    query.validate(false)?;
    let intermediate = command.contains_key("intermediate");
    let explain = command.get_str("explain").ok().map(|verbosity| explain::Request {
        verbosity: if verbosity == "QUERY_PLANNER" { Verbosity::QueryPlanner } else { Verbosity::ExecutionStats },
        index: "default".to_owned(),
        cursor_options: None,
        optimization_flags: None,
        started: (std::time::Instant::now(), explain::Usage::now()),
    });
    let sequence_tokens = command.get_bool("tokens").unwrap_or(false);
    let options = RowOptions { sequence_tokens, intermediate, omit_rows: false, explained: explain.is_some() };
    let size = command.get_i32("batchSize").map_or(101, |size| usize::try_from(size).unwrap());
    let mut execution = Execution::new(query, engine, options, usize::MAX)?;
    let summary = execution.start(size, explain)?;
    if let Some(mut explain) = summary.explain {
        // The reference's harness opens its cursors with id 1.
        explain::set_cursor(&mut explain, 1);
        return Ok(doc! {"explain": explain}.into());
    }
    let meta = if intermediate {
        doc! {"rows": summary.meta_rows}
    } else {
        summary.meta
    };
    let mut batches: Vec<Vec<Document>> = Vec::new();
    for _ in 0..command.get_i32("batches").unwrap_or(1) {
        batches.push(execution.rows(size)?.iter().map(|row| Document::try_from(&**row).unwrap()).collect());
    }
    Ok(doc! {"meta": meta, "batches": batches.into_iter().map(Bson::from).collect::<Vec<_>>()}.into())
}

fn documents(input: &Document, key: &str) -> Vec<Document> {
    input.get_array(key).unwrap().iter().map(|document| document.as_document().unwrap().clone()).collect()
}

/// The empty index of a definition, with its synonyms.
fn engine(input: &Document) -> Engine {
    let definition = input.get_document("definition").unwrap();
    let parsed = crate::definition::parse(crate::definition::IndexKind::Search, definition, &Context::root()).unwrap();
    let mut engine = Engine::new("default", definition).with_vectors(Schema::from(&parsed));
    for (name, documents) in input.get_document("synonyms").unwrap_or(&doc! {}) {
        let named = |synonym: &&Bson| synonym.as_document().and_then(|synonym| synonym.get_str("name").ok()) == Some(name);
        let synonym = definition.get_array("synonyms").unwrap().iter().find(named).unwrap().as_document().unwrap();
        let documents: Vec<Document> = documents.as_array().unwrap().iter().map(|d| d.as_document().unwrap().clone()).collect();
        let mapping = SynonymMapping::new(Analyzer::stock(synonym.get_str("analyzer").unwrap()).unwrap(), &documents).unwrap();
        engine.synonyms.insert(name.clone(), Synonyms { status: Detail::new(SynonymStatus::Ready, None), mapping: Some(mapping) });
    }
    engine
}

fn answer(input: &serde_json::Value) -> String {
    let input: Document = Bson::try_from(input.clone()).unwrap().as_document().unwrap().clone();
    let mut engine = engine(&input);
    input.get_array("docs").unwrap().iter().for_each(|document| engine.upsert(document.as_document().unwrap()));
    let run = |query: &Bson| {
        let operator = super::parse_operator(&Context::root(), query.as_document().unwrap()).map_err(|e| e.to_string())?;
        let hit = |(doc, score): (u32, f32)| {
            let id = engine.id_of(doc).map_or_else(|| format!("?{doc}"), |id| id.clone().into_relaxed_extjson().to_string());
            format!("{id}:{:x}", score.to_bits())
        };
        Ok(operator.query(&engine)?.run(&engine).into_iter().map(hit).collect::<Vec<_>>().join(" "))
    };
    let answers = input.get_array("queries").unwrap().iter().map(|query| {
        let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(query)));
        found.unwrap_or_else(|_panic| Err("PANIC".to_owned())).unwrap_or_else(|e: String| format!("ERR {e}"))
    });
    serde_json::json!({"r": answers.collect::<Vec<_>>()}).to_string()
}
