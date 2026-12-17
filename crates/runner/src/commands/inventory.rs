//! `runner inventory`: the error message and feature inventories of chapter 17 ("Knowing the
//! suite is complete").
//!
//! Errors are the string literals of the statements that build a `BsonParseException` or an
//! `InvalidQueryException`, report a parse error through `handleSemanticError` or
//! `handleUnexpectedType`, or describe a gRPC status, plus the code names of `Errors.java`.
//! A message counts as covered when its longest literal part, between format placeholders,
//! appears in a scenario. Features are the names the parsers declare with `Field.builder`; one
//! counts as covered when a scenario uses it as a key. Everything not covered must be listed in
//! `conformance/COVERAGE.md`, in backticks, with the reason it cannot be reached.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::LazyLock;

use clap::Args;
use fancy_regex::Regex;

const JAVA_ROOT: &str = "src/main/java/com/xgen/mongot";
const ERRORS_FILE: &str = "util/mongodb/Errors.java";
/// Shorter parts are too common to say anything about coverage, such as "' at ".
const MIN_MESSAGE_PART: usize = 6;

#[derive(Debug, Args)]
pub struct InventoryArgs {
    /// The conformance directory: scenarios and COVERAGE.md.
    #[arg(long, default_value = "conformance")]
    conformance: PathBuf,
    /// A mongot checkout at reference.yaml's commit.
    #[arg(long)]
    source: PathBuf,
}

pub async fn run(args: InventoryArgs) -> anyhow::Result<ExitCode> {
    let java = read_java(&args.source.join(JAVA_ROOT))?;
    let scenarios = read_suite(&args.conformance)?;
    let listed = std::fs::read_to_string(args.conformance.join("COVERAGE.md")).unwrap_or_default();
    let keys = scenario_keys(&scenarios);
    let inventories = [
        (
            "error messages",
            missing(error_messages(&java), |m| scenarios.contains(m)),
        ),
        (
            "error codes",
            missing(error_codes(&java), |c| scenarios.contains(c)),
        ),
        (
            "parser fields",
            missing(field_names(&java), |f| keys.contains(f)),
        ),
    ];
    let mut unlisted = 0;
    for (name, missing) in &inventories {
        let open: Vec<_> = missing
            .iter()
            .filter(|(item, _)| !listed.contains(&format!("`{item}`")))
            .collect();
        println!(
            "{name}: {} not in a scenario, {} of them not in COVERAGE.md",
            missing.len(),
            open.len()
        );
        for (item, files) in &open {
            println!(
                "  `{item}`  {}",
                files.iter().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        unlisted += open.len();
    }
    Ok(if unlisted == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Java sources by path under the package root, without line comments.
fn read_java(root: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    static LINE_COMMENT: LazyLock<Regex> = LazyLock::new(|| regex(r"(?m)^\s*//.*$"));
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "java") {
                let text = std::fs::read_to_string(&path)?;
                let relative = path.strip_prefix(root)?.to_string_lossy().into_owned();
                files.insert(relative, LINE_COMMENT.replace_all(&text, "").into_owned());
            }
        }
    }
    Ok(files)
}

/// Every scenario, golden and fixture recipe, concatenated: what the suite sends and expects.
fn read_suite(conformance: &Path) -> anyhow::Result<String> {
    let mut text = String::new();
    for (dir, extension) in [
        ("scenarios", "yaml"),
        ("goldens", "json"),
        ("fixtures", "yaml"),
    ] {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(conformance.join(dir))?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<_, _>>()?;
        paths.sort();
        for path in paths
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == extension))
        {
            text.push_str(&std::fs::read_to_string(path)?);
            text.push('\n');
        }
    }
    Ok(text)
}

/// The items `covered` rejects, with the files that declare them.
fn missing(
    items: BTreeMap<String, BTreeSet<String>>,
    covered: impl Fn(&str) -> bool,
) -> BTreeMap<String, BTreeSet<String>> {
    items
        .into_iter()
        .filter(|(item, _)| !covered(item))
        .collect()
}

/// The longest literal part of each error message, by the files that build it.
fn error_messages(java: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<String>> {
    static TRIGGER: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"new (BsonParseException|InvalidQueryException)\(|handleSemanticError\(|handleUnexpectedType\(|withDescription\(",
        )
    });
    static CONCAT: LazyLock<Regex> = LazyLock::new(|| regex(r#""\s*\+\s*""#));
    static LITERAL: LazyLock<Regex> = LazyLock::new(|| regex(r#""((?:[^"\\]|\\.)*)""#));
    static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| regex(r"%[sdf]|\{\}|\\n"));
    let mut messages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (file, text) in java {
        for statement in text.split(';') {
            if !TRIGGER.is_match(statement).unwrap_or(false) {
                continue;
            }
            let joined = CONCAT.replace_all(statement, "");
            let longest = LITERAL
                .captures_iter(joined.as_ref())
                .filter_map(|c| c.ok()?.get(1).map(|m| m.as_str().to_owned()))
                .max_by_key(String::len);
            let Some(message) = longest else { continue };
            let part = PLACEHOLDER
                .split(&message)
                .filter_map(Result::ok)
                .map(|p| unescape(p.trim()))
                .max_by_key(String::len)
                .unwrap_or_default();
            if part.len() >= MIN_MESSAGE_PART {
                messages.entry(part).or_default().insert(file.clone());
            }
        }
    }
    messages
}

/// The code names of `Errors.java`, such as `IndexNotFound`.
fn error_codes(java: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<String>> {
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| regex(r#"new Error\(\s*\d+\s*,\s*"(\w+)"\s*\)"#));
    let Some(text) = java.get(ERRORS_FILE) else {
        return BTreeMap::new();
    };
    CODE.captures_iter(text)
        .filter_map(|c| Some(c.ok()?.get(1)?.as_str().to_owned()))
        .map(|name| (name, BTreeSet::from([ERRORS_FILE.to_owned()])))
        .collect()
}

/// The names declared with `Field.builder("name")`, by the files that declare them.
fn field_names(java: &BTreeMap<String, String>) -> BTreeMap<String, BTreeSet<String>> {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| regex(r#"Field\.builder\(\s*"([^"]+)""#));
    let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (file, text) in java {
        for capture in FIELD.captures_iter(text).filter_map(Result::ok) {
            if let Some(name) = capture.get(1) {
                names
                    .entry(name.as_str().to_owned())
                    .or_default()
                    .insert(file.clone());
            }
        }
    }
    names
}

/// Every mapping key the scenarios use, quoted or not.
fn scenario_keys(scenarios: &str) -> BTreeSet<String> {
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| regex(r#"(?:^|[\s{,\[])"?([A-Za-z_$][\w$.]*)"?\s*:"#));
    KEY.captures_iter(scenarios)
        .filter_map(|c| Some(c.ok()?.get(1)?.as_str().to_owned()))
        .collect()
}

fn unescape(text: &str) -> String {
    text.replace("\\\"", "\"").replace("\\\\", "\\")
}

#[expect(
    clippy::expect_used,
    reason = "every pattern is a literal that compiles"
)]
fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid literal pattern")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn java(text: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("index/Q.java".to_owned(), text.to_owned())])
    }

    #[test]
    fn a_message_is_its_longest_part_between_placeholders() {
        let found = error_messages(&java(
            r#"throw new InvalidQueryException(String.format("path '%s' is not indexed " + "as a number", path));"#,
        ));
        assert_eq!(
            found.keys().collect::<Vec<_>>(),
            ["' is not indexed as a number"]
        );
    }

    #[test]
    fn short_messages_are_left_out() {
        assert!(error_messages(&java(r#"context.handleSemanticError("bad");"#)).is_empty());
    }

    #[test]
    fn field_names_are_the_builder_arguments() {
        let found = field_names(&java(
            r#"Field.builder("numCandidates").intField().required();"#,
        ));
        assert_eq!(found.keys().collect::<Vec<_>>(), ["numCandidates"]);
    }

    #[test]
    fn scenario_keys_are_found_quoted_and_inside_flow_mappings() {
        let keys = scenario_keys("a:\n  {b: 1, \"c\": [ {d: 2} ]}\n  text: \"e: f\"");
        assert!(
            ["a", "b", "c", "d", "text"]
                .iter()
                .all(|k| keys.contains(*k))
        );
        assert!(!keys.contains("f"));
    }
}
