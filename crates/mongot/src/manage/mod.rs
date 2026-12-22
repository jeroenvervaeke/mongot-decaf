//! `manageSearchIndex`: create, list, update and drop indexes in the catalog on mongod.

mod create;
mod list;
mod request;
mod status;
mod update;

use bson::Document;

use crate::app::App;
use crate::definition::{IndexDefinition, Stage};
use crate::errors::{COMMAND_FAILED, ErrorCode, coded_error, error_body};
use request::{Command, Request};

const BAD_VALUE: ErrorCode = ErrorCode(2, "BadValue");
const INDEX_NOT_FOUND: ErrorCode = ErrorCode(27, "IndexNotFound");
const INDEX_ALREADY_EXISTS: ErrorCode = ErrorCode(68, "IndexAlreadyExists");
const INVALID_INDEX_SPECIFICATION_OPTION: ErrorCode = ErrorCode(197, "InvalidIndexSpecificationOption");
const INDEX_INFORMATION_TOO_LARGE: ErrorCode = ErrorCode(396, "IndexInformationTooLarge");

/// A sub-command that did not succeed: the error code and the text of the reply.
struct Failure(ErrorCode, String);

impl From<crate::store::MetadataError> for Failure {
    fn from(error: crate::store::MetadataError) -> Self {
        Self(COMMAND_FAILED, error.to_string())
    }
}

type Outcome = Result<Document, Failure>;

/// The first step of the reference's command that rejects one of `definitions`, with its
/// message. The steps run over all definitions of a command before the next step starts.
fn rejected<'a>(app: &App, definitions: impl Iterator<Item = (&'a str, &'a IndexDefinition)>) -> Option<(Stage, String)> {
    let invalid = definitions.filter_map(|(name, d)| d.validate(name, app.config.max_embedded_layers()).err());
    invalid.min_by_key(|(stage, _)| *stage)
}

/// Runs the sub-command in `userCommand` and returns the reply. The outcome is counted by the
/// name of the first field that names a sub-command (`AicCommandMetrics`).
pub async fn run(app: &App, body: &Document) -> Document {
    let started = std::time::Instant::now();
    let reply = reply(app, body).await;
    let names = ["createSearchIndexes", "updateSearchIndex", "dropSearchIndex", "listSearchIndexes"];
    let named = |key: &String| names.into_iter().find(|name| *name == key.trim_start_matches('$'));
    let command = body.get_document("userCommand").ok().and_then(|user| user.keys().find_map(named)).unwrap_or("unknown");
    let succeeded = reply.get_i32("ok").is_ok_and(|ok| ok == 1);
    if !succeeded {
        let code = reply.get_str("codeName").unwrap_or("Exception");
        crate::metrics::count("indexManagement.commandFailures", &[("command", command), ("codeName", code)]);
    }
    let outcome = if succeeded { "success" } else { "failed" };
    crate::metrics::record("indexManagement.commandLatency", &[("command", command), ("outcome", outcome)], started.elapsed());
    reply
}

async fn reply(app: &App, body: &Document) -> Document {
    let (request, command) = match Request::parse(body) {
        Ok(parsed) => parsed,
        Err(e) => return error_body(&e.to_string()),
    };
    if let Err(e) = app.topology.require_match().await {
        return coded_error(COMMAND_FAILED, &e.to_string());
    }
    let outcome = match command {
        Command::Create(indexes) => create::run(app, &request, indexes).await,
        Command::List(target) => list::run(app, &request, &target).await,
        Command::Update(target, update) => update::update(app, &request, &target, *update).await,
        Command::Drop(target) => update::drop(app, &request, &target).await,
    };
    outcome.unwrap_or_else(|Failure(code, message)| coded_error(code, &message))
}
