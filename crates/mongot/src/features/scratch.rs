//! Development aid: runs the searches of `SCENARIOS=<file>` whose scenario id starts with one of
//! `ONLY=<prefixes>` in-process. `cargo test -p mongot scratch_features -- --ignored --nocapture`.

use std::collections::HashMap;

use bson::{Bson, Document};
use serde_json::{Map, Value};

use super::*;
use crate::definition::{self, IndexKind};
use crate::engine::vector::Schema;
use crate::engine::{SynonymMapping, Synonyms};
use crate::model::{Detail, SynonymStatus};

/// Applies YAML merge keys.
fn merged(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            let base = map.get("<<").map(merged);
            let bases = match base {
                Some(Value::Array(bases)) => bases,
                other => other.into_iter().collect(),
            };
            bases.iter().filter_map(Value::as_object).for_each(|base| out.extend(base.clone()));
            map.iter().filter(|(key, _)| *key != "<<").for_each(|(key, value)| drop(out.insert(key.clone(), merged(value))));
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(merged).collect()),
        other => other.clone(),
    }
}

fn to_bson(value: &Value) -> Bson {
    Bson::try_from(repeated(value)).unwrap()
}

/// Applies `$$repeat`.
fn repeated(value: &Value) -> Value {
    match value {
        Value::Object(map) => match map.get("$$repeat") {
            Some(repeat) => repeat["string"].as_str().unwrap().repeat(repeat["times"].as_u64().unwrap() as usize).into(),
            None => Value::Object(map.iter().map(|(k, v)| (k.clone(), repeated(v))).collect()),
        },
        Value::Array(items) => Value::Array(items.iter().map(repeated).collect()),
        other => other.clone(),
    }
}

fn substitute(value: &Value, captured: &HashMap<String, Value>) -> Value {
    match value {
        Value::Object(map) => match map.get("$$ref").and_then(Value::as_str).and_then(|name| captured.get(name)) {
            Some(value) => value.clone(),
            None => Value::Object(map.iter().map(|(k, v)| (k.clone(), substitute(v, captured))).collect()),
        },
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute(v, captured)).collect()),
        other => other.clone(),
    }
}

thread_local! {
    /// The recorded values of the step that runs, by path.
    static GOLDEN: std::cell::RefCell<Value> = const { std::cell::RefCell::new(Value::Null) };
}

/// What is wrong with a value that has to equal the recorded one.
fn golden(path: &str, got: Option<&Bson>) -> Option<String> {
    let path = path.replace('[', ".").replace(']', "");
    let prefix = if path.starts_with("explain") { "reply" } else { "reply.cursor" };
    let want = GOLDEN.with_borrow(|golden| golden.get(format!("{prefix}.{path}")).cloned());
    let Some(want) = want else {
        let id = got.map(|_| path.contains("searchScore")).unwrap_or_default();
        return if id { None } else { Some(format!("{path}: no golden")) };
    };
    let same = got.is_some_and(|got| got.clone().into_canonical_extjson() == to_bson(&want).into_canonical_extjson());
    let got = got.map_or("nothing".into(), |got| got.clone().into_relaxed_extjson().to_string());
    if same { None } else { Some(format!("{path}: got  {got}\n  want {}", to_bson(&want).into_relaxed_extjson())) }
}

fn mismatch(path: &str, want: &Value, got: Option<&Bson>) -> Option<String> {
    let fail =
        || Some(format!("{path}: got {} want {want}", got.map_or("nothing".into(), |v| v.clone().into_relaxed_extjson().to_string())));
    if let Value::Object(map) = want {
        if let Some((operator, argument)) = map.iter().next().filter(|(key, _)| key.starts_with("$$")) {
            return match operator.as_str() {
                "$$unordered" => {
                    let mut left: Vec<Bson> = got.and_then(Bson::as_array).cloned().unwrap_or_default();
                    for item in argument.as_array().unwrap() {
                        let Some(at) = left.iter().position(|value| mismatch(path, item, Some(value)).is_none()) else { return fail() };
                        left.remove(at);
                    }
                    if left.is_empty() { None } else { fail() }
                }
                "$$contains" | "$$regex" => {
                    let text = got.and_then(Bson::as_str).unwrap_or_default();
                    let argument = argument.as_str().unwrap();
                    let ok =
                        if operator == "$$regex" { regex::Regex::new(argument).unwrap().is_match(text) } else { text.contains(argument) };
                    if ok { None } else { fail() }
                }
                "$$golden" => golden(path, got),
                "$$absent" => got.map(|_| format!("{path}: present")),
                "$$type" => {
                    let same = match argument.as_str().unwrap() {
                        "object" => got.is_some_and(|got| got.as_document().is_some()),
                        "double" => got.is_some_and(|got| got.as_f64().is_some()),
                        "long" => got.is_some_and(|got| got.as_i64().is_some()),
                        "int" => got.is_some_and(|got| got.as_i32().is_some()),
                        "bool" => got.is_some_and(|got| got.as_bool().is_some()),
                        _ => got.is_some(),
                    };
                    if same { None } else { fail() }
                }
                "$$partial" => {
                    let Some(document) = got.and_then(Bson::as_document) else { return fail() };
                    let wanted = argument.as_object().unwrap();
                    wanted.iter().find_map(|(key, want)| mismatch(&format!("{path}.{key}"), want, document.get(key)))
                }
                _ => None,
            };
        }
        if map.keys().all(|key| !key.starts_with('$') || key.starts_with("$search")) {
            let Some(document) = got.and_then(Bson::as_document) else { return fail() };
            if document.len() != map.len() {
                return fail();
            }
            return map.iter().find_map(|(key, want)| mismatch(&format!("{path}.{key}"), want, document.get(key)));
        }
    }
    if let Value::Array(items) = want {
        let Some(values) = got.and_then(Bson::as_array).filter(|values| values.len() == items.len()) else { return fail() };
        return items.iter().zip(values).enumerate().find_map(|(at, (want, got))| mismatch(&format!("{path}[{at}]"), want, Some(got)));
    }
    let (want, number) = (to_bson(want), |value: &Bson| crate::engine::Value::of(value).and_then(|value| value.number()));
    let same =
        got.is_some_and(|got| *got == want || (matches!(want, Bson::Double(v) if v.is_nan()) && number(got).is_some_and(|n| n.1.is_nan())));
    if same { None } else { fail() }
}

#[test]
#[ignore]
fn scratch_features() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../conformance");
    let file = std::env::var("SCENARIOS").unwrap();
    let only = std::env::var("ONLY").unwrap_or_default();
    let text = std::fs::read_to_string(format!("{root}/scenarios/{file}.yaml")).unwrap();
    let file: Value = merged(&serde_norway::from_str(&text).unwrap());
    let limits: Vec<&str> = include_str!("scratch/limits.txt").lines().filter(|line| !line.starts_with('#')).collect();
    let (mut passed, mut failed, mut limited) = (0, 0, 0);
    for scenario in file["scenarios"].as_array().unwrap() {
        let id = scenario["id"].as_str().unwrap();
        if !only.split(',').any(|prefix| id.starts_with(prefix)) {
            continue;
        }
        let mut engines: HashMap<(String, String), Engine> = HashMap::new();
        let mut cursor: Option<Execution> = None;
        for index in scenario["setup"]["indexes"].as_array().into_iter().flatten() {
            let Some(definition) = to_bson(&index["definition"]).as_document().cloned() else { continue };
            let (ns, name) = (index["ns"].as_str().unwrap().to_owned(), index["name"].as_str().unwrap_or("default").to_owned());
            let kind = if index["type"] == "vectorSearch" { IndexKind::VectorSearch } else { IndexKind::Search };
            let Ok(parsed) = definition::parse(kind, &definition, &Context::root()) else { continue };
            let mut engine = Engine::new(&name, &definition).with_vectors(Schema::from(&parsed));
            let collections = || scenario["setup"]["mongod"]["collections"].as_array().into_iter().flatten();
            let docs = |ns: &str| -> Vec<Document> {
                let docs = collections().filter(|collection| collection["ns"] == ns).flat_map(|c| c["docs"].as_array()).flatten();
                docs.map(|doc| to_bson(doc).as_document().unwrap().clone()).collect()
            };
            docs(&ns).iter().for_each(|doc| engine.upsert(doc));
            let database = ns.split('.').next().unwrap_or_default();
            let sources: Vec<_> =
                engine.synonym_sources().iter().map(|s| (s.name.clone(), s.analyzer.clone(), s.source["collection"].clone())).collect();
            for (name, analyzer, collection) in sources {
                let mapping = Some(SynonymMapping::new(analyzer, &docs(&format!("{database}.{collection}"))));
                engine.synonyms.insert(
                    name,
                    Synonyms {
                        status: Detail::new(SynonymStatus::Ready, mapping.clone().and_then(Result::err)),
                        mapping: mapping.and_then(Result::ok),
                    },
                );
            }
            engines.insert((ns, name), engine);
        }
        let mut size_of_last = 101;
        let (mut captured, mut problems) = (HashMap::new(), Vec::new());
        for (at, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            let send = substitute(&step["client"]["send"], &captured);
            let size = send["cursorOptions"]["batchSize"].as_u64().map_or(size_of_last, |size| size as usize);
            size_of_last = if send.get("cursorOptions").is_some() { size } else { size_of_last };
            if let (Some(_), Some(cursor)) = (send.get("getMore"), &mut cursor) {
                let rows: Vec<Bson> = cursor.rows(size).unwrap().iter().map(|row| Document::try_from(row).unwrap().into()).collect();
                let expect = if step["client"]["expect"].is_null() { &step["expect"] } else { &step["client"]["expect"] };
                let want = expect["reply"]["cursor"].get("nextBatch");
                problems.extend(want.and_then(|want| mismatch("nextBatch", want, Some(&rows.into()))).map(|p| format!("{at}: {p}")));
                continue;
            }
            let (Some(name), Some(query)) = (send["search"].as_str(), send.get("query")) else {
                if step.get("client").is_some() {
                    problems.push(format!("{at}: skipped"));
                }
                continue;
            };
            let expect = &step["client"]["expect"]["reply"];
            let expect = if expect.is_null() { &step["expect"]["reply"] } else { expect };
            let Some(engine) = engines
                .get(&(format!("{}.{name}", send["$db"].as_str().unwrap()), query["index"].as_str().unwrap_or("default").to_owned()))
            else {
                problems.push(format!("{at}: no index"));
                continue;
            };
            let explain = send["explain"]["verbosity"].as_str().map(|verbosity| explain::Request {
                verbosity: bson::deserialize_from_bson(verbosity.into()).unwrap_or(explain::Verbosity::QueryPlanner),
                index: "default".to_owned(),
                cursor_options: None,
                optimization_flags: to_bson(&send["optimizationFlags"]).as_document().cloned(),
                started: (std::time::Instant::now(), explain::Usage::now()),
            });
            let recorded = std::fs::read_to_string(format!("{root}/goldens/{id}.json")).unwrap_or("{}".to_owned());
            let recorded: Value = serde_json::from_str(&recorded).unwrap();
            GOLDEN.set(recorded["steps"][at.to_string()].clone());
            let options = RowOptions {
                explained: explain.is_some(),
                sequence_tokens: send["cursorOptions"]["requiresSearchSequenceToken"] == true,
                intermediate: send.get("intermediate").is_some(),
                omit_rows: send["optimizationFlags"]["omitSearchDocumentResults"] == true,
            };
            let query = to_bson(query);
            let Some(query) = query.as_document() else { continue };
            let results = SearchQuery::parse(query.clone()).map_err(|e| e.to_string()).and_then(|query| {
                query.validate(options.omit_rows)?;
                let mut execution = Execution::new(query, engine, options, 1024)?;
                let summary = execution.start(size, explain)?;
                let rows: Vec<Bson> = execution.rows(size)?.iter().map(|row| Document::try_from(row).unwrap().into()).collect();
                cursor = Some(execution);
                Ok((summary, rows))
            });
            let problem = match (&results, expect.get("errmsg")) {
                (Err(error), Some(want)) => mismatch("errmsg", want, Some(&error.as_str().into())),
                (Err(error), None) => Some(format!("error {error}")),
                (Ok(_), Some(want)) => Some(format!("no error, want {want}")),
                (Ok((results, rows)), None) => {
                    if let Some(capture) = step["client"]["capture"].as_object().or(step["capture"].as_object()) {
                        for (name, path) in capture {
                            let mut value = Some(bson::bson!({"reply": {"cursor": {"nextBatch": rows.clone()}}}));
                            for segment in path.as_str().unwrap().split('.') {
                                value = value.and_then(|value| match value {
                                    Bson::Document(mut document) => document.remove(segment),
                                    Bson::Array(items) => items.get(segment.parse::<usize>().ok()?).cloned(),
                                    _ => None,
                                });
                            }
                            value.into_iter().for_each(|value| drop(captured.insert(name.clone(), value.into_relaxed_extjson())));
                        }
                    }
                    let batch = expect["cursor"].get("nextBatch").and_then(|want| mismatch("nextBatch", want, Some(&rows.clone().into())));
                    let explain =
                        expect.get("explain").and_then(|want| mismatch("explain", want, results.explain.clone().map(Bson::from).as_ref()));
                    batch.or(explain).or_else(|| {
                        expect["vars"].get("SEARCH_META").and_then(|want| mismatch("meta", want, Some(&results.meta.clone().into())))
                    })
                }
            };
            problems.extend(problem.map(|problem| format!("{at}: {problem}")));
        }
        let is_limit = limits.contains(&id);
        if problems.is_empty() && is_limit {
            failed += 1;
            println!("FAIL {id}: passes, but is listed in scratch/limits.txt");
        } else if problems.is_empty() {
            passed += 1;
        } else if is_limit {
            limited += 1;
        } else {
            failed += 1;
            println!("FAIL {id}: {}", problems.join("\n      ").chars().take(6000).collect::<String>());
        }
    }
    println!("{passed} passed, {failed} failed, {limited} known limits of this harness");
    assert_eq!(failed, 0);
}
