//! `getMore` and `killCursors`: the commands that address cursors a stream created.

use bson::{Document, doc};
use serde::{Deserialize, Deserializer};

use super::{BatchReply, Outcome, SOFT_LIMIT_BYTES};
use crate::app::App;
use crate::bsonx::encode;
use crate::bsonx::{Context, from_document};
use crate::cursor::CursorOptions;
use crate::errors::CommandError;
use crate::metrics::commands::COMMANDS;
use crate::stop::Stop;
use crate::stream::StreamContext;

/// A cursor id, which is positive.
#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct CursorId(#[serde(deserialize_with = "positive")] i64);

fn positive<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let id = i64::deserialize(deserializer)?;
    let positive = (id > 0).then_some(id);
    positive.ok_or_else(|| serde::de::Error::custom("must be positive"))
}

#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct GetMore {
    get_more: CursorId,
    #[serde(default)]
    cursor_options: CursorOptions,
}

#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields")]
struct KillCursors {
    cursors: Vec<CursorId>,
}

type Reply = Result<Outcome, CommandError>;

/// The next batch of a cursor.
pub fn get_more(app: &App, context: &StreamContext, body: &Document) -> Reply {
    let request: GetMore = from_document(&Context::root(), body)?;
    let (CursorId(id), options) = (request.get_more, request.cursor_options);
    if options.docs_requested.and(options.batch_size).is_some() {
        let message = "at most one of [docsRequested, batchSize] may be present";
        return Err(Context::root().child("cursorOptions").error(message).into());
    }
    context.check_owned("getMore", &[id])?;
    // A dropped index takes its cursors with it.
    app.cursors.sweep(app.config.idle_cursors().0, &app.indexes.serving());
    let limit = SOFT_LIMIT_BYTES.saturating_sub(BatchReply::envelope_bytes(None, None));
    let stop = Stop::new(context.cancelled.clone(), None);
    let cursor = app.cursors.next_batch_within(stop, id, limit, options, None).unwrap_or_else(|reason| Err(super::stopped(&reason, "")))?;
    Ok((COMMANDS.get_more.encode(&BatchReply::new(cursor, None))?, Vec::new()))
}

/// Kills the cursors and reports every id as killed, whether it was open or not
/// (`KillCursorsResponseProxy`).
pub fn kill_cursors(app: &App, context: &StreamContext, body: &Document) -> Reply {
    let request: KillCursors = from_document(&Context::root(), body)?;
    let ids: Vec<i64> = request.cursors.iter().map(|id| id.0).collect();
    context.check_owned("killCursors", &ids)?;
    ids.iter().for_each(|id| app.cursors.kill(*id));
    let reply = doc! {
        "ok": 1.0,
        "cursorsKilled": ids,
        "cursorsNotFound": [],
        "cursorsAlive": [],
        "cursorsUnknown": [],
    };
    Ok((encode(&reply)?, Vec::new()))
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(doc! {"getMore": 0_i64}, "\"getMore\" must be positive")]
    #[case(doc! {"getMore": "abc"}, "\"getMore\" must be a number")]
    #[case(doc! {"getMore": 1.5}, "\"getMore\" must be a long")]
    #[case(doc! {"getMore": 3, "cursorOptions": {"batchSize": -3}}, "\"cursorOptions.batchSize\" cannot be negative")]
    fn rejects_a_malformed_getmore(#[case] body: Document, #[case] message: &str) {
        let error = from_document::<GetMore>(&Context::root(), &body).unwrap_err();
        assert_eq!(error.to_string(), message);
    }

    #[rstest]
    #[case(doc! {"killCursors": "c"}, "\"cursors\" is required")]
    #[case(doc! {"cursors": [5_i64, 0_i64]}, "\"cursors[1]\" must be positive")]
    fn rejects_a_malformed_killcursors(#[case] body: Document, #[case] message: &str) {
        let error = from_document::<KillCursors>(&Context::root(), &body).unwrap_err();
        assert_eq!(error.to_string(), message);
    }
}
