//! Command matchers, fault rules and the recording of the proxy.

use std::time::Duration;

use bson::{Bson, Document};

use crate::captures::Captures;
use crate::matcher::{GoldenMode, Matcher, Path};
use crate::template::Template;

use super::wire;

/// A command matcher from a scenario, with the captures it may refer to.
#[derive(Debug, Clone)]
pub struct CommandMatcher {
    template: Template,
    captures: Captures,
}

impl CommandMatcher {
    pub fn new(template: Template, captures: Captures) -> Self {
        Self { template, captures }
    }

    /// Whether a command matches: `command` is the first key,
    /// `ns` the namespace, `pipeline0` the first stage; other keys match the body.
    pub fn matches(&self, command: &Document) -> bool {
        let Template::Document(entries) = &self.template else {
            return false;
        };
        let matcher = Matcher::new(&self.captures, GoldenMode::Record);
        entries.iter().all(|(key, expected)| {
            let actual = match key.as_str() {
                "command" => command.keys().next().cloned().map(Bson::String),
                "ns" => wire::command_ns(command).map(Bson::String),
                "pipeline0" => wire::pipeline0(command).map(Bson::String),
                other => command.get(other).cloned(),
            };
            matcher
                .check(expected, actual.as_ref(), &Path::root(key))
                .is_ok()
        })
    }
}

/// What a fault does to a matching command.
#[derive(Debug, Clone)]
pub struct FaultAction {
    pub delay: Option<Duration>,
    pub reply: Option<Document>,
    pub close_connection: bool,
    pub transform: Option<Transform>,
}

/// Edits to a real reply, by dotted path.
#[derive(Debug, Clone, Default)]
pub struct Transform {
    pub set: Vec<(String, Bson)>,
    pub unset: Vec<String>,
}

impl Transform {
    pub fn apply(&self, reply: &mut Document) {
        for (path, value) in &self.set {
            set_path(reply, path, value.clone());
        }
        for path in &self.unset {
            unset_path(reply, path);
        }
    }
}

/// How many more times a fault fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remaining {
    Count(u32),
    Always,
}

/// An armed fault.
#[derive(Debug, Clone)]
pub struct FaultRule {
    pub matcher: CommandMatcher,
    pub remaining: Remaining,
    pub action: FaultAction,
}

/// How a command frame is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    OpMsg,
    /// OP_QUERY, which drivers still use for the `isMaster` handshake.
    Legacy,
}

impl FaultRule {
    /// Takes one firing if the rule matches and has firings left. A legacy frame only takes
    /// rules that need no OP_MSG reply: a delay or a closed connection.
    pub fn take(&mut self, command: &Document, framing: Framing) -> Option<FaultAction> {
        let needs_op_msg = self.action.reply.is_some() || self.action.transform.is_some();
        if (framing == Framing::Legacy && needs_op_msg) || !self.matcher.matches(command) {
            return None;
        }
        match &mut self.remaining {
            Remaining::Always => Some(self.action.clone()),
            Remaining::Count(0) => None,
            Remaining::Count(n) => {
                *n -= 1;
                Some(self.action.clone())
            }
        }
    }
}

/// One command mongot sent, as the proxy recorded it.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub seq: u64,
    pub connection: u64,
    pub member: usize,
    pub app_name: Option<String>,
    /// The command as sent, driver envelope included.
    pub command: Document,
    pub reply: Option<Document>,
}

fn set_path(doc: &mut Document, path: &str, value: Bson) {
    match path.split_once('.') {
        None => {
            doc.insert(path, value);
        }
        Some((head, rest)) => {
            if let Ok(inner) = doc.get_document_mut(head) {
                set_path(inner, rest, value);
            }
        }
    }
}

fn unset_path(doc: &mut Document, path: &str) {
    match path.split_once('.') {
        None => {
            doc.remove(path);
        }
        Some((head, rest)) => {
            if let Ok(inner) = doc.get_document_mut(head) {
                unset_path(inner, rest);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn matcher(src: &str) -> CommandMatcher {
        let template = Template::from_yaml(&serde_norway::from_str(src).unwrap()).unwrap();
        CommandMatcher::new(template, Captures::default())
    }

    #[test]
    fn matches_command_ns_and_first_stage() {
        let cmd = doc! {"aggregate": "movies", "pipeline": [{"$changeStream": {}}], "$db": "test"};
        assert!(
            matcher("{command: aggregate, ns: test.movies, pipeline0: $changeStream}")
                .matches(&cmd)
        );
        assert!(!matcher("{command: aggregate, ns: test.books}").matches(&cmd));
        assert!(!matcher("{command: find}").matches(&cmd));
    }

    #[test]
    fn other_keys_match_the_body() {
        let cmd = doc! {"aggregate": "movies", "hint": {"$natural": 1}, "$db": "test"};
        assert!(matcher("{command: aggregate, hint: {$natural: 1}}").matches(&cmd));
        assert!(!matcher("{command: aggregate, hint: {_id: 1}}").matches(&cmd));
    }

    #[test]
    fn counted_faults_run_out_and_always_faults_do_not() {
        let action = FaultAction {
            delay: None,
            reply: None,
            close_connection: true,
            transform: None,
        };
        let cmd = doc! {"find": "movies", "$db": "test"};
        let mut once = FaultRule {
            matcher: matcher("{command: find}"),
            remaining: Remaining::Count(1),
            action: action.clone(),
        };
        assert!(once.take(&cmd, Framing::OpMsg).is_some());
        assert!(once.take(&cmd, Framing::OpMsg).is_none());
        let mut always = FaultRule {
            matcher: matcher("{command: find}"),
            remaining: Remaining::Always,
            action,
        };
        assert!(always.take(&cmd, Framing::OpMsg).is_some());
        assert!(always.take(&cmd, Framing::OpMsg).is_some());
    }

    #[test]
    fn legacy_frames_take_only_faults_without_a_reply() {
        let cmd = doc! {"isMaster": 1, "helloOk": true};
        let mut close = FaultRule {
            matcher: matcher("{command: isMaster}"),
            remaining: Remaining::Always,
            action: FaultAction {
                delay: None,
                reply: None,
                close_connection: true,
                transform: None,
            },
        };
        assert!(close.take(&cmd, Framing::Legacy).is_some());
        let mut reply = FaultRule {
            matcher: matcher("{command: isMaster}"),
            remaining: Remaining::Count(1),
            action: FaultAction {
                delay: None,
                reply: Some(doc! {"ok": 0}),
                close_connection: false,
                transform: None,
            },
        };
        assert!(reply.take(&cmd, Framing::Legacy).is_none());
        assert!(reply.take(&cmd, Framing::OpMsg).is_some());
    }

    #[test]
    fn transform_sets_and_unsets_dotted_paths() {
        let mut reply =
            doc! {"cursor": {"postBatchResumeToken": {"_data": "x"}, "id": 0_i64}, "ok": 1};
        Transform {
            set: vec![("cursor.postBatchResumeToken".to_owned(), Bson::Null)],
            unset: vec!["cursor.id".to_owned()],
        }
        .apply(&mut reply);
        assert_eq!(
            reply,
            doc! {"cursor": {"postBatchResumeToken": null}, "ok": 1}
        );
    }
}
