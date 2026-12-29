//! mongot: the search process that runs next to mongod.

mod analysis;
mod app;
mod bootstrap;
mod bsonx;
mod bulkhead;
mod commands;
mod config;
mod cursor;
mod data_lock;
mod definition;
mod disk;
mod embedding;
mod engine;
mod errors;
#[cfg(test)]
mod fake_mongod;
mod features;
mod ftdc;
mod health;
mod indexes;
mod java;
mod journal;
mod json;
mod live;
mod log;
mod manage;
mod memory;
mod metrics;
mod model;
mod models;
mod mongod;
mod offload;
mod overrides;
mod panics;
mod probe;
mod query;
mod replication;
mod scoped;
#[cfg(test)]
mod scratch;
mod search;
mod server;
mod server_state;
mod stop;
mod store;
mod stored;
mod stream;
mod tls;
mod topology;
mod vector_search;
mod view;

use std::process::ExitCode;

use bson::oid::ObjectId;

use config::Config;
use log::OrCrash;

pub(crate) const BOOTSTRAP: &str = "com.xgen.mongot.config.provider.community.OnPremMongotBootstrapper";
/// Building and merging segments allocates much for a short time. This allocator has threads of
/// its own that give the memory back to the system within seconds; with the one of glibc the
/// process keeps several times the size of the index.
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// The stack of the threads that run commands. A query is a tree that is read, rewritten and run by
/// functions that call themselves, and a full stack ends the process. Only what is used takes memory.
pub(crate) const STACK_BYTES: usize = 64 << 20;

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(panics::logged));
    rayon::ThreadPoolBuilder::new().stack_size(STACK_BYTES).build_global().or_crash("failed to bootstrap");
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(STACK_BYTES).build();
    // The main thread has a small stack, so it only waits.
    let runtime = runtime.or_crash("failed to bootstrap");
    runtime.block_on(async { tokio::spawn(run()).await }).unwrap_or(ExitCode::FAILURE)
}

/// Runs `work` with the stack that commands have in the server.
#[cfg(test)]
fn on_command_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(STACK_BYTES).spawn(work).unwrap().join().unwrap()
}

async fn run() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        // The reference's launcher script passes one empty argument when it gets none.
        args.push(String::new());
    }
    let cli = match config::cli::parse(&args) {
        Ok(cli) => cli,
        // The reference ignores picocli's exit code, so a usage error exits 0 as well.
        Err((text, to_stderr)) => {
            if to_stderr {
                eprintln!("{text}")
            } else {
                println!("{text}")
            }
            return ExitCode::SUCCESS;
        }
    };
    if cli.health_check {
        return probe::run(&cli).await;
    }
    info!("com.xgen.mongot.community.MongotCommunity", "[Starting Mongot]", "mongotVersion" => config::cli::VERSION);
    if let Some(file) = &cli.test_overrides {
        overrides::enable(file).or_crash("failed to read --internalTestOverrides");
    }
    let (mut config, unknown_fields) = Config::load(&cli).or_crash("failed to parse config file");
    config.list_all_indexes_for_testing = cli.list_all_indexes_for_testing;
    if let Some(logging) = &config.logging {
        log::set_level(logging.verbosity.as_deref().unwrap_or("INFO"));
        if let Some(path) = &logging.log_path {
            info!(BOOTSTRAP, "Configuring logging to file", "logPath" => path);
            log::write_to_file(path).or_crash("failed to bootstrap");
        }
    }
    let data_path = std::path::PathBuf::from(&config.storage.data_path.0);
    std::fs::create_dir_all(&data_path).or_crash("failed to create data directory");
    let _lock = data_lock::lock(&data_path).or_crash("failed to bootstrap");
    engine::sources::DIRECTORY.get_or_init(|| data_path.clone());
    let threads = config.advanced_configs.replication.mongodb.num_indexing_threads.as_ref();
    if let Some(threads) = threads.and_then(|threads| usize::try_from(threads.0).ok()) {
        engine::load::INDEXING_THREADS.get_or_init(|| threads);
    }
    let server_id = server_id(&data_path).or_crash("failed to bootstrap");
    log::set_server(&server_id.to_hex(), config.server.name.as_deref());
    info!(BOOTSTRAP, "Starting server with server info", "serverInfo" => server_id.to_hex());
    if !unknown_fields.is_empty() {
        let fields: Vec<String> = unknown_fields.iter().map(ToString::to_string).collect();
        warn!(BOOTSTRAP, &format!("Ignoring unrecognized field(s) in mongot config file: {}", fields.join("; ")));
    }
    bootstrap::serve(config, &data_path, server_id).await
}

/// The server id is made once per data directory and kept in `serverId.txt`.
fn server_id(data_path: &std::path::Path) -> Result<ObjectId, Box<dyn std::error::Error>> {
    let file = data_path.join("serverId.txt");
    let stored = std::fs::read_to_string(&file).unwrap_or_default();
    if !stored.trim().is_empty() {
        return Ok(ObjectId::parse_str(stored.trim())?);
    }
    let id = ObjectId::new();
    std::fs::write(file, id.to_hex())?;
    info!("com.xgen.mongot.config.provider.community.CommunityServerIdProvider", "Generated new server id", "serverId" => id.to_hex());
    Ok(id)
}
