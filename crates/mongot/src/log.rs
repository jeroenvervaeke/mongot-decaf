//! JSON log lines in the shape of the Java mongot's logback encoder, on stdout or in a file.

use std::fmt::Display;
use std::fs::File;
use std::io::Write;
use std::sync::RwLock;

use serde_json::{Map, Value, json};

static SINK: RwLock<Sink> = RwLock::new(Sink { level: Level::Info, server: Vec::new(), file: None });

struct Sink {
    level: Level,
    /// `serverId` and `serverName`, once they are known.
    server: Vec<(String, Value)>,
    file: Option<File>,
}

/// Log severities, written to the `s` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

const LEVELS: [(&str, Level); 4] = [("DEBUG", Level::Debug), ("INFO", Level::Info), ("WARN", Level::Warn), ("ERROR", Level::Error)];

/// Lines below the level named `verbosity` are dropped from now on. As in logback, a name that
/// is not a level means INFO.
pub fn set_level(verbosity: &str) {
    let level = LEVELS.iter().find(|(name, _)| name.eq_ignore_ascii_case(verbosity));
    configure(|sink| sink.level = level.map_or(Level::Info, |(_, level)| *level));
}

/// From now on every line carries the server id and, when set, the server name.
pub fn set_server(id: &str, name: Option<&str>) {
    configure(|sink| {
        sink.server.push(("serverId".into(), json!(id)));
        sink.server.extend(name.map(|name| ("serverName".into(), json!(name))));
    });
}

/// From now on lines go to the file at `path`, not to stdout.
pub fn write_to_file(path: &str) -> std::io::Result<()> {
    let file = File::options().create(true).append(true).open(path)?;
    configure(|sink| sink.file = Some(file));
    Ok(())
}

/// Writes one line. `logger` is the Java class name the reference logs under, `attr` a JSON object.
pub fn log(level: Level, logger: &str, msg: &str, attr: Value) {
    let Ok(sink) = SINK.read() else { return };
    if level < sink.level {
        return;
    }
    let now = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S.%3f+0000").to_string();
    let severity = LEVELS.iter().find(|(_, l)| *l == level).map(|(name, _)| *name);
    let mut line = Map::from_iter([("t".to_owned(), json!(now)), ("s".to_owned(), json!(severity))]);
    line.insert("svc".into(), json!("MONGOT"));
    line.extend(sink.server.clone());
    line.extend([("ctx".to_owned(), json!("main")), ("n".to_owned(), json!(logger))]);
    line.insert("msg".into(), json!(msg));
    if attr.as_object().is_some_and(|a| !a.is_empty()) {
        line.insert("attr".into(), attr);
    }
    let line = format!("{}\n", Value::Object(line));
    // A closed stdout or a full disk must not take the server down.
    drop(match &sink.file {
        Some(file) => (&mut &*file).write_all(line.as_bytes()),
        None => std::io::stdout().lock().write_all(line.as_bytes()),
    });
}

/// The logger of everything that ends the process.
pub const CRASH: &str = "com.xgen.mongot.util.Crash";

/// `Crash.now()`: one ERROR line with the cause in `attr.crashLog`, then exit code 1 without
/// running the shutdown sequence.
pub fn crash(reason: &str, cause: impl Display) -> ! {
    let attr = json!({"crashLog": format!("{reason}\n{cause}"), "shutdownStarted": false});
    log(Level::Error, CRASH, reason, attr);
    std::process::exit(1)
}

/// `Crash.because(reason).ifThrows(...)` for a `Result`.
pub trait OrCrash<T> {
    fn or_crash(self, reason: &str) -> T;
}

impl<T, E: Display> OrCrash<T> for Result<T, E> {
    fn or_crash(self, reason: &str) -> T {
        self.unwrap_or_else(|cause| crash(reason, cause))
    }
}

/// An error with its causes, as a Java stack trace names them. It goes into `attr.stack_trace`.
pub fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let text = |error: &(dyn std::error::Error + 'static)| {
        error.downcast_ref::<mongodb::error::Error>().map_or_else(|| error.to_string(), crate::mongod::describe)
    };
    let causes = std::iter::successors(error.source(), |cause| cause.source());
    std::iter::once(text(error)).chain(causes.map(|cause| format!("Caused by: {}", text(cause)))).collect::<Vec<_>>().join("\n")
}

fn configure(change: impl FnOnce(&mut Sink)) {
    if let Ok(mut sink) = SINK.write() {
        change(&mut sink);
    }
}

/// `info!("com.xgen.Class", "message", "key" => value, ...)`.
#[macro_export]
macro_rules! info {
    ($logger:expr, $msg:expr $(, $k:literal => $v:expr)* $(,)?) => {
        $crate::log::log($crate::log::Level::Info, $logger, $msg, serde_json::json!({$($k: $v),*}))
    };
}

#[macro_export]
macro_rules! warn {
    ($logger:expr, $msg:expr $(, $k:literal => $v:expr)* $(,)?) => {
        $crate::log::log($crate::log::Level::Warn, $logger, $msg, serde_json::json!({$($k: $v),*}))
    };
}

#[macro_export]
macro_rules! error {
    ($logger:expr, $msg:expr $(, $k:literal => $v:expr)* $(,)?) => {
        $crate::log::log($crate::log::Level::Error, $logger, $msg, serde_json::json!({$($k: $v),*}))
    };
}

#[cfg(test)]
pub mod tests {
    use std::process::Command;

    /// Asserts that `test`, an ignored test that ends its process, exits with code 1 and logs
    /// `reason` as a crash. It runs in a process of its own.
    pub fn assert_crashes(test: &str, reason: &str) {
        let run = Command::new(std::env::current_exe().unwrap()).args([test, "--exact", "--ignored", "--nocapture"]).output().unwrap();
        let printed = String::from_utf8_lossy(&run.stdout);
        assert_eq!(run.status.code(), Some(1), "{printed}");
        let line = printed.lines().find(|line| line.contains("com.xgen.mongot.util.Crash")).unwrap_or_default();
        assert!(line.contains(&format!("\"msg\":\"{reason}\"")), "{printed}");
    }
}
