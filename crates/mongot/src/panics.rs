//! What a panic does to the work around it. The index or the process must not go on as if
//! nothing happened: a command gets an error reply, an index fails, and the process ends when
//! work panics that it cannot do without.

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, PanicHookInfo, catch_unwind};

use futures::FutureExt;

use crate::log::{CRASH, crash};

tokio::task_local! {
    /// The logger of the task that runs.
    static TASK_LOGGER: &'static str;
}

thread_local! {
    /// The logger of the work that runs on this thread without waiting.
    static THREAD_LOGGER: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// What `work` gives, or the text of its panic, which the panic hook logs under `logger`.
pub async fn caught<T>(logger: &'static str, work: impl Future<Output = T>) -> Result<T, String> {
    TASK_LOGGER.scope(logger, AssertUnwindSafe(work).catch_unwind()).await.map_err(text)
}

/// What `work` gives, or the text of its panic, for work that does not wait.
pub fn attempt<T>(logger: &'static str, work: impl FnOnce() -> T) -> Result<T, String> {
    let outer = THREAD_LOGGER.replace(Some(logger));
    let result = catch_unwind(AssertUnwindSafe(work)).map_err(text);
    THREAD_LOGGER.set(outer);
    result
}

/// The panic hook: one line in the log, in place of the text that Rust writes to stderr.
pub fn logged(panic: &PanicHookInfo<'_>) {
    let trace = format!("{panic}\n{}", Backtrace::force_capture());
    crate::warn!(task_logger(), "unexpected exception", "stack_trace" => trace);
}

/// The logger of the work that runs here. A panic that nothing handles is for `Crash`, as an
/// uncaught exception is in the reference.
pub fn task_logger() -> &'static str {
    TASK_LOGGER.try_with(|logger| *logger).ok().or_else(|| THREAD_LOGGER.get()).unwrap_or(CRASH)
}

/// Starts a task that the process cannot do without: a panic in it ends the process for `reason`,
/// as in the reference, where a supervisor starts it again.
pub fn spawn(reason: &'static str, work: impl Future<Output = ()> + Send + 'static) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { caught(CRASH, work).await.unwrap_or_else(|panic| crash(reason, panic)) })
}

/// Runs the work of a thread that the process cannot do without, like [`spawn`].
pub fn run<T>(reason: &'static str, work: impl FnOnce() -> T) -> T {
    attempt(CRASH, work).unwrap_or_else(|panic| crash(reason, panic))
}

/// `Throwable.getMessage`.
fn text(panic: Box<dyn Any + Send>) -> String {
    let text = panic.downcast::<String>().map(|text| *text);
    text.or_else(|panic| panic.downcast::<&str>().map(|text| (*text).to_owned())).unwrap_or_else(|_| crate::java::NO_MESSAGE.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::tests::assert_crashes;

    #[tokio::test]
    async fn a_panic_is_an_error_with_its_text() {
        assert_eq!(caught("a logger", async { 1 }).await, Ok(1));
        assert_eq!(caught("a logger", async { panic!("a bug") }).await, Err::<(), _>("a bug".to_owned()));
        assert_eq!(caught("a logger", async { panic!("bug {}", 2) }).await, Err::<(), _>("bug 2".to_owned()));
        assert_eq!(attempt("a logger", || panic!("a bug")), Err::<(), _>("a bug".to_owned()));
    }

    /// The hook is for the whole process, so the panics are logged in a process of their own.
    #[test]
    fn a_panic_is_logged_under_the_logger_of_its_work() {
        let test = "panics::tests::panics_with_loggers";
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--ignored", "--nocapture"])
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&run.stdout);
        let loggers: Vec<&str> = printed
            .lines()
            .filter(|line| line.contains("unexpected exception"))
            .filter_map(|line| line.split("\"n\":\"").nth(1)?.split('"').next())
            .collect();
        assert_eq!(loggers, ["task", "thread", "inner", "thread", CRASH], "{printed}");
    }

    #[tokio::test]
    #[ignore = "sets the panic hook of its process"]
    async fn panics_with_loggers() {
        std::panic::set_hook(Box::new(logged));
        caught("task", async { panic!("a bug") }).await.unwrap_err();
        attempt("thread", || {
            panic!("a bug");
        })
        .unwrap_err();
        attempt("thread", || {
            attempt("inner", || panic!("a bug")).unwrap_err();
            panic!("a bug");
        })
        .unwrap_err();
        std::thread::spawn(|| panic!("a bug")).join().unwrap_err();
    }

    #[rstest::rstest]
    #[case("panics::tests::a_task_panics", "failed to run a task")]
    #[case("panics::tests::a_thread_panics", "failed to run a thread")]
    fn a_panic_in_the_background_ends_the_process(#[case] test: &str, #[case] reason: &str) {
        assert_crashes(test, reason);
    }

    #[tokio::test]
    #[ignore = "ends its process"]
    async fn a_task_panics() {
        spawn("failed to run a task", async { panic!("a bug") }).await.unwrap();
    }

    #[test]
    #[ignore = "ends its process"]
    fn a_thread_panics() {
        run("failed to run a thread", || panic!("a bug"));
    }
}
