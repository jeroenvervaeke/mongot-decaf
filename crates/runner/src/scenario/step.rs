use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::Namespace;
use crate::template::Template;

/// One step: exactly one action, with an optional expectation and captures.
#[derive(Debug, Clone)]
pub struct Step {
    pub action: Action,
    pub expect: Option<Template>,
    /// Name to dotted path in the step's result.
    pub capture: BTreeMap<String, String>,
    pub note: Option<String>,
}

/// The action of a step.
#[derive(Debug, Clone)]
pub enum Action {
    Client(ClientStep),
    Mongod(MongodStep),
    Mongot(MongotStep),
    Wait(WaitStep),
    Http(HttpStep),
    Embedding(EmbeddingStep),
    Files(FilesStep),
    Logs(LogsStep),
    Hook(HookStep),
}

/// A step that is not one action with known keys.
#[derive(Debug, thiserror::Error)]
pub enum StepError {
    #[error("a step must be a mapping")]
    NotAMapping,
    #[error("a step needs exactly one action key, found {0:?}")]
    ActionCount(Vec<String>),
    #[error("unknown action `{0}`")]
    UnknownAction(String),
    #[error("invalid `{action}` step: {source}")]
    Invalid {
        action: String,
        source: serde_json::Error,
    },
}

impl<'de> Deserialize<'de> for Step {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Step::try_from(value).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<Value> for Step {
    type Error = StepError;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let Value::Object(mut map) = value else {
            return Err(StepError::NotAMapping);
        };
        let expect = take(&mut map, "expect", "expect")?;
        let capture = take(&mut map, "capture", "capture")?.unwrap_or_default();
        let note = take(&mut map, "note", "note")?;
        let keys: Vec<String> = map.keys().cloned().collect();
        let [name] = keys.as_slice() else {
            return Err(StepError::ActionCount(keys));
        };
        let value = map.remove(name.as_str()).unwrap_or(Value::Null);
        let invalid = |source| StepError::Invalid {
            action: name.clone(),
            source,
        };
        let action = match name.as_str() {
            "client" => Action::Client(serde_json::from_value(value).map_err(invalid)?),
            "mongod" => Action::Mongod(serde_json::from_value(value).map_err(invalid)?),
            "mongot" => Action::Mongot(serde_json::from_value(value).map_err(invalid)?),
            "wait" => Action::Wait(serde_json::from_value(value).map_err(invalid)?),
            "http" => Action::Http(serde_json::from_value(value).map_err(invalid)?),
            "embedding" => Action::Embedding(serde_json::from_value(value).map_err(invalid)?),
            "files" => Action::Files(serde_json::from_value(value).map_err(invalid)?),
            "logs" => Action::Logs(serde_json::from_value(value).map_err(invalid)?),
            "hook" => Action::Hook(serde_json::from_value(value).map_err(invalid)?),
            other => return Err(StepError::UnknownAction(other.to_owned())),
        };
        Ok(Step {
            action,
            expect,
            capture,
            note,
        })
    }
}

fn take<T: serde::de::DeserializeOwned>(
    map: &mut Map<String, Value>,
    key: &str,
    action: &str,
) -> Result<Option<T>, StepError> {
    map.remove(key)
        .map(|v| {
            serde_json::from_value(v).map_err(|source| StepError::Invalid {
                action: action.to_owned(),
                source,
            })
        })
        .transpose()
}

/// `client`: mongod calling mongot over gRPC.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawClientStep")]
pub struct ClientStep {
    pub stream: Option<String>,
    pub method: Option<Method>,
    /// Request metadata; `null` removes a default header.
    pub headers: BTreeMap<String, Option<String>>,
    pub authority: Option<String>,
    pub tls: Option<TlsFiles>,
    pub send: Option<Template>,
    pub send_raw: Option<SendRaw>,
    pub is_async: bool,
    /// A step that acts on an open stream instead of sending.
    pub control: Option<StreamControl>,
    pub expect_closed: Option<Template>,
}

/// What a client step does to an open stream without sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamControl {
    /// Collect the reply of the last async send.
    AwaitReply,
    HalfClose,
    Cancel,
}

impl TryFrom<RawClientStep> for ClientStep {
    type Error = String;

    fn try_from(raw: RawClientStep) -> Result<Self, Self::Error> {
        let control = match (raw.await_reply, raw.half_close, raw.cancel) {
            (false, false, false) => None,
            (true, false, false) => Some(StreamControl::AwaitReply),
            (false, true, false) => Some(StreamControl::HalfClose),
            (false, false, true) => Some(StreamControl::Cancel),
            _ => return Err("awaitReply, halfClose and cancel exclude each other".to_owned()),
        };
        Ok(Self {
            stream: raw.stream,
            method: raw.method,
            headers: raw.headers,
            authority: raw.authority,
            tls: raw.tls,
            send: raw.send,
            send_raw: raw.send_raw,
            is_async: raw.is_async,
            control,
            expect_closed: raw.expect_closed,
        })
    }
}

/// The client step as the format writes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the format's own flags; ClientStep turns them into StreamControl"
)]
struct RawClientStep {
    pub stream: Option<String>,
    pub method: Option<Method>,
    /// Request metadata; `null` removes a default header.
    #[serde(default)]
    pub headers: BTreeMap<String, Option<String>>,
    pub authority: Option<String>,
    pub tls: Option<TlsFiles>,
    pub send: Option<Template>,
    pub send_raw: Option<SendRaw>,
    #[serde(default, rename = "async")]
    pub is_async: bool,
    #[serde(default)]
    pub await_reply: bool,
    #[serde(default)]
    pub half_close: bool,
    #[serde(default)]
    pub cancel: bool,
    pub expect_closed: Option<Template>,
}

/// The gRPC method a client step calls.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Method {
    Named(MethodName),
    Full {
        #[serde(rename = "fullName")]
        full_name: String,
    },
}

/// The method names of the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MethodName {
    Search,
    VectorSearch,
    Manage,
    Command,
    CommandAuthenticated,
    Health,
}

/// Exact bytes sent as one gRPC message.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRaw {
    pub hex: String,
}

/// Client certificate and CA files for a TLS connection.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TlsFiles {
    pub ca_file: Option<String>,
    pub certificate_key_file: Option<String>,
}

/// `mongod`: change the replica set's data or behaviour, or assert on what mongot sent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub enum MongodStep {
    Insert {
        ns: Namespace,
        docs: Vec<Template>,
    },
    InsertGenerated {
        ns: Namespace,
        count: u32,
        doc: Template,
    },
    Update {
        ns: Namespace,
        filter: Template,
        update: Template,
        #[serde(default)]
        multi: bool,
    },
    Replace {
        ns: Namespace,
        filter: Template,
        doc: Template,
    },
    Delete {
        ns: Namespace,
        filter: Template,
    },
    DropCollection {
        ns: Namespace,
    },
    RenameCollection {
        from: Namespace,
        to: Namespace,
        #[serde(default, rename = "dropTarget")]
        drop_target: bool,
    },
    DropDatabase {
        db: String,
    },
    Transaction(Vec<MongodStep>),
    StepDown(Template),
    TruncateOplogBefore(String),
    Find(FindStep),
    AdminCommand(Template),
    StopMember(Member),
    StartMember(Member),
    RestartMember(Member),
    ClearFaults(bool),
    Mark(String),
    Fault(Fault),
    ExpectReceived(ExpectReceived),
}

/// `find` on the primary, by namespace or by database and collection.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindStep {
    pub ns: Option<Namespace>,
    pub db: Option<String>,
    pub collection: Option<Template>,
    pub filter: Template,
}

/// Which replica set members a member step addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Member {
    Primary,
    Secondary,
    All,
}

/// A scripted proxy reply for the commands that match.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Fault {
    #[serde(rename = "match")]
    pub matcher: Template,
    pub times: Times,
    pub reply: Option<Template>,
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub close_connection: bool,
    pub transform_reply: Option<TransformReply>,
}

/// How often a fault fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Times {
    Count(u32),
    Always,
}

impl<'de> Deserialize<'de> for Times {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(s) if s == "always" => Ok(Self::Always),
            Value::Number(n) => n
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(Self::Count)
                .ok_or_else(|| serde::de::Error::custom("times must be a small positive number")),
            other @ (Value::Null
            | Value::Bool(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_)) => Err(serde::de::Error::custom(format!(
                "times must be a number or \"always\", found {other:?}"
            ))),
        }
    }
}

/// Edits to the real reply of a faulted command.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransformReply {
    #[serde(default)]
    pub set: BTreeMap<String, Template>,
    #[serde(default)]
    pub unset: Vec<String>,
}

/// An assertion on the commands mongot sent, from the proxy's recording.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectReceived {
    #[serde(rename = "match")]
    pub matcher: Template,
    pub since: Option<String>,
    pub count: Option<Template>,
    pub first: Option<Template>,
    pub last: Option<Template>,
}

/// `mongot`: control the process.
#[derive(Debug, Clone)]
pub enum MongotStep {
    Restart,
    Kill,
    Stop,
    Start(StartOptions),
    StopAsync,
    Signal(String),
    ExpectExit(Box<ExpectExit>),
    Run(RunArgs),
    StartExpectFailure(Box<StartExpectFailure>),
    ReplaceDataDir(String),
    RestartWithConfig(serde_norway::Value),
}

impl<'de> Deserialize<'de> for MongotStep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        enum Complex {
            Start(StartOptions),
            StopAsync(bool),
            Signal(String),
            ExpectExit(Box<ExpectExit>),
            Run(RunArgs),
            StartExpectFailure(Box<StartExpectFailure>),
            ReplaceDataDir(String),
            RestartWithConfig(serde_norway::Value),
        }
        let value = Value::deserialize(deserializer)?;
        if let Some(s) = value.as_str() {
            return match s {
                "restart" => Ok(Self::Restart),
                "kill" => Ok(Self::Kill),
                "stop" => Ok(Self::Stop),
                "start" => Ok(Self::Start(StartOptions::default())),
                other => Err(serde::de::Error::custom(format!(
                    "unknown mongot step `{other}`"
                ))),
            };
        }
        let complex: Complex = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(match complex {
            Complex::Start(o) => Self::Start(o),
            Complex::StopAsync(true) => Self::StopAsync,
            Complex::StopAsync(false) => {
                return Err(serde::de::Error::custom("stopAsync must be true"));
            }
            Complex::Signal(s) => Self::Signal(s),
            Complex::ExpectExit(e) => Self::ExpectExit(e),
            Complex::Run(r) => Self::Run(r),
            Complex::StartExpectFailure(f) => Self::StartExpectFailure(f),
            Complex::ReplaceDataDir(d) => Self::ReplaceDataDir(d),
            Complex::RestartWithConfig(c) => Self::RestartWithConfig(c),
        })
    }
}

/// Options for one start.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StartOptions {
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Start without `--config`.
    #[serde(default)]
    pub no_config: bool,
    /// Return once the container runs, without waiting for the gRPC port.
    #[serde(default)]
    pub no_wait: bool,
}

/// Waits for mongot to exit.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ExpectExit {
    pub exit_code: Template,
    pub timeout_ms: Option<u64>,
}

/// Runs the binary once with raw arguments.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunArgs {
    pub args: Vec<String>,
}

/// A start that must fail.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StartExpectFailure {
    pub exit_code: Template,
    pub log: Option<Template>,
    pub stdout: Option<Template>,
    pub stderr: Option<Template>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub timeout_ms: Option<u64>,
}

/// `wait`: poll until a condition holds, or cross a configured interval.
#[derive(Debug, Clone)]
pub enum WaitStep {
    Index { index: WaitIndex, timeout_ms: u64 },
    Until { step: Box<Step>, timeout_ms: u64 },
    Ms(u64),
}

/// The user-visible status of an index to wait for.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitIndex {
    pub ns: Namespace,
    pub name: String,
    pub status: String,
}

impl<'de> Deserialize<'de> for WaitStep {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Raw {
            index: Option<WaitIndex>,
            until: Option<Value>,
            ms: Option<u64>,
            timeout_ms: Option<u64>,
        }
        let raw = Raw::deserialize(deserializer)?;
        match (raw.index, raw.until, raw.ms, raw.timeout_ms) {
            (Some(index), None, None, Some(timeout_ms)) => Ok(Self::Index { index, timeout_ms }),
            (None, Some(until), None, Some(timeout_ms)) => Ok(Self::Until {
                step: Box::new(Step::try_from(until).map_err(serde::de::Error::custom)?),
                timeout_ms,
            }),
            (None, None, Some(ms), None) => Ok(Self::Ms(ms)),
            _ => Err(serde::de::Error::custom(
                "wait needs index and timeoutMs, until and timeoutMs, or ms",
            )),
        }
    }
}

/// `http`: a request to the health or metrics port.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpStep {
    pub get: Option<String>,
    pub post: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub port: HttpPort,
    pub tls: Option<TlsFiles>,
}

/// The two HTTP ports of mongot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HttpPort {
    HealthCheck,
    Metrics,
}

/// `embedding`: script or inspect the fake embedding provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub enum EmbeddingStep {
    Fault(EmbeddingFault),
    ExpectReceived(EmbeddingExpect),
}

/// A scripted answer of the fake provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EmbeddingFault {
    pub times: Times,
    pub status: Option<u16>,
    pub body: Option<Template>,
    pub delay_ms: Option<u64>,
}

/// An assertion on the requests the fake provider received.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EmbeddingExpect {
    pub count: Option<Template>,
    pub last: Option<Template>,
    pub last_headers: Option<Template>,
}

/// `files`: read or write files in the mongot container.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub enum FilesStep {
    ExpectExists(String),
    ExpectAbsent(String),
    ExpectJson {
        path: String,
        json: Template,
    },
    ExpectMatch {
        path: Option<String>,
        dir: Option<String>,
        regex: String,
    },
    PatchJson {
        path: String,
        set: BTreeMap<String, Template>,
    },
    Write(FileWrite),
}

/// A file to write, given literally or derived from the base config.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FileWrite {
    pub path: String,
    pub content: Option<String>,
    pub mode: Option<String>,
    #[serde(default)]
    pub from_base_config: bool,
    pub merge: Option<serde_norway::Value>,
    #[serde(default)]
    pub remove: Vec<String>,
}

/// `logs`: assert on mongot's JSON log lines.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LogsStep {
    pub expect_line: Option<Template>,
    pub expect_no_line: Option<Template>,
    pub occurrence: Option<usize>,
    pub source: Option<String>,
    pub timeout_ms: Option<u64>,
}

/// `hook`: the test-only interface of the patched image.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookStep {
    pub health: HealthState,
}

/// The health state a hook forces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HealthState {
    Healthy,
    Unhealthy,
}
