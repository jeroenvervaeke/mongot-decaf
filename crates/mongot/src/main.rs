//! mongot: the search process that runs next to mongod.

mod analysis;
mod app;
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
mod overrides;
mod panics;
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

use std::net::{SocketAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use bson::oid::ObjectId;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

use app::App;
use config::{Config, TlsMode};
use embedding::views::Views;
use embedding::writer::ViewAccess;
use indexes::metadata::MetadataUpdater;
use log::OrCrash;
use mongod::DEFAULT_CONNECTIONS;
use mongodb::options::ServerAddress;
use replication::mongod::{Member, Mongod};
use replication::{Replicator, Settings, SyncSource};
use topology::{Topology, TopologyError};

const BOOTSTRAP: &str = "com.xgen.mongot.config.provider.community.OnPremMongotBootstrapper";
/// `HttpServers`: a port that is still in use is tried again every second for a minute.
const BIND_ATTEMPTS: u32 = 60;
/// How long the gRPC server waits for the first metadata updater run before it starts.
const FIRST_RUN_WAIT: Duration = Duration::from_secs(10);
/// `GrpcStreamingServer`: how long shutdown waits for open streams.
const GRPC_DRAIN: Duration = Duration::from_secs(60);

/// Building and merging segments allocates much for a short time. This allocator has threads of
/// its own that give the memory back to the system within seconds; with the one of glibc the
/// process keeps several times the size of the index.
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// The stack of the threads that run commands. A query is a tree that is read, rewritten and run by
/// functions that call themselves, and a full stack ends the process. Only what is used takes memory.
const STACK_BYTES: usize = 64 << 20;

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
    serve(config, &data_path, server_id).await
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

/// `OnPremMongotBootstrapper.bootstrap` from the first connection to mongod on, then the
/// shutdown sequence when SIGTERM arrives.
async fn serve(config: Config, data_path: &std::path::Path, server_id: ObjectId) -> ExitCode {
    embedding::check_limits(&config.advanced_configs.auto_embedding.materialized_view).or_crash("failed to bootstrap");
    let source = &config.sync_source;
    let options = mongod::options(&source.replica_set).await.unwrap_or_else(|e| log::crash(e.reason(), e));
    let hosts = mongod::SyncHosts::discover(options.clone(), source.replication_reader.clone()).await.or_crash("failed to bootstrap");
    let hosts = Arc::new(hosts);
    let sync_host = hosts.select();
    let client = |description, connections| mongod::client(options.clone(), description, connections).or_crash("failed to bootstrap");

    let metrics = start_metrics(&config).await;
    let advanced = &config.advanced_configs;
    let ftdc = if advanced.ftdc.enabled {
        let cpus = std::thread::available_parallelism().map_or(1, |cpus| i32::try_from(cpus.get()).unwrap_or(i32::MAX));
        let mut metadata = bson::doc! {
            "serverId": server_id.to_hex(),
            "configuration": ftdc::without_nulls(bson::serialize_to_bson(&config).or_crash("failed to initialize ftdc")),
            "hostInfo": {"hostName": rustix::system::uname().nodename().to_string_lossy().into_owned(), "numCpus": cpus},
            "buildInfo": {"configPath": data_path.to_string_lossy().into_owned(), "mongotVersion": config::cli::VERSION},
        };
        metadata.extend(config.server.name.clone().map(|name| ("serverName".to_owned(), name.into())));
        let ftdc = ftdc::Ftdc::initialize(data_path, &advanced.ftdc, metadata).or_crash("failed to initialize ftdc");
        let period = Duration::from_millis(advanced.ftdc.collection_period_millis.unsigned_abs().into());
        Some(tokio::spawn(ftdc.report(period)))
    } else {
        info!(BOOTSTRAP, "FTDC reporter not enabled");
        None
    };
    metrics::start(data_path);
    metrics::gauge("build.version", &[("version", config::cli::VERSION)]).set(1.0);
    let tracing = config.tracing.as_ref().is_some_and(|tracing| tracing.enabled);
    metrics::gauge("tracing.enabled", &[]).set(f64::from(u8::from(tracing)));
    if tracing {
        info!(BOOTSTRAP, "OTEL tracing enabled; traces export as OTLP-JSON through mongot logs.");
    }
    let disk = panics::spawn("failed to update disk metrics", disk::monitor(data_path.to_owned(), advanced.disk_monitor.clone()));
    let memory = panics::spawn("failed to update memory metrics", memory::monitor());
    log_executor(&advanced.search_query_admission_control);
    info!("com.xgen.mongot.index.lucene.LuceneGlobalSettings", "Lucene max clause count set", "maxClauseCount" => config.max_clause_count());
    engine::MAX_CLAUSES.get_or_init(|| config.max_clause_count());
    let view_settings = &advanced.auto_embedding.materialized_view;
    let embedding = config.embedding.as_ref();
    let embedder = embedding.and_then(|e| embedding::Embedder::start(e, view_settings)).map(Arc::new);

    let router = match &source.router {
        Some(router) => Some(mongod::options(router).await.unwrap_or_else(|e| log::crash(e.reason(), e))),
        None => None,
    };
    let metadata_clients = {
        // `mongosSingleHostReplicationUri`: the first router host.
        let router = router.clone().and_then(|options| options.hosts.first().cloned().map(|host| (options, host)));
        let options = options.clone();
        SyncSource::follow(hosts.clone(), sync_host.clone(), move |member| mongod::MetadataClients::new(&options, member, router.clone()))
    };
    let mongod_version = match metadata_clients.now() {
        Some(clients) => mongod::refresh_server_info(&clients.server_info).await,
        None => None,
    };
    let topology = Arc::new(Topology::new(client("MongodTopologyMonitor", DEFAULT_CONNECTIONS), source.router.is_some()));
    let topology_monitor = panics::spawn("failed to monitor the topology", {
        let topology = topology.clone();
        async move { topology.monitor().await }
    });
    match topology.require_match().await {
        Ok(()) => info!(BOOTSTRAP, "Bootstrap topology check passed: syncSource.router matches cluster topology."),
        Err(e @ (TopologyError::Sharded | TopologyError::NotSharded)) => log::crash(
            "Bootstrap topology check failed: syncSource.router does not match the actual cluster topology; update the mongot config and restart.",
            e,
        ),
        Err(TopologyError::Unavailable) => {
            info!(BOOTSTRAP, "Bootstrap topology check skipped. mongod might not be available yet.Continuing bootstrap.")
        }
    }

    let last_run = match journal::read(data_path) {
        Ok(last_run) => last_run,
        Err(e @ journal::JournalError::Unreadable(_)) => log::crash("failed to read config journal", e),
        Err(e @ journal::JournalError::Unsupported(_)) => log::crash("failed to initialize from config journal", e),
    };
    journal::refresh_feature_flags(data_path).or_crash("failed to bootstrap");
    let catalog_options = mongod::options(source.catalog()).await.unwrap_or_else(|e| log::crash(e.reason(), e));
    let store =
        store::Store::new(&mongod::client(catalog_options, "mongot metadata service", DEFAULT_CONNECTIONS).or_crash("failed to bootstrap"));
    let synonym_router = router.map(|options| {
        let client = mongod::client(options, "mongos synonym sync", DEFAULT_CONNECTIONS).or_crash("failed to bootstrap");
        replication::mongod::Mongod::new(client)
    });
    let replicator = |settings: Settings, has_optime: bool| {
        let (options, sync, streams) = (options.clone(), settings.sync_connections(), settings.concurrent_change_streams);
        let (reader, prefix) = (source.replication_reader.clone(), settings.filled.prefix());
        // The options made a client before, so they are valid.
        let connect = move |member: ServerAddress| {
            let replication = |description, connections| {
                mongod::replication_client(options.clone(), member.clone(), description, connections, prefix).ok()
            };
            let metered = mongod::metered(options.clone(), "steady state sync", prefix);
            let streams = Mongod::over(mongod::Cluster::new(metered, reader.clone(), "steady state sync", streams).ok()?);
            let optime = match has_optime {
                true => Some(mongod::direct_client(options.clone(), member.clone(), "periodic optime fetcher", DEFAULT_CONNECTIONS).ok()?),
                false => None,
            };
            let host = if let ServerAddress::Tcp { host, .. } = &member { host.clone() } else { member.to_string() };
            let member = Member::new(host, replication("initial sync and session refresh", sync)?, streams);
            Some(optime.into_iter().fold(member, Member::with_optime))
        };
        Replicator::new(SyncSource::follow(hosts.clone(), sync_host.clone(), connect), settings, data_path)
            .with_embedder(embedder.clone())
            .with_synonym_router(synonym_router.clone())
    };
    drop(panics::spawn("failed to report what replication waits for", replication::limits::report()));
    // `AutoEmbeddingMongoClient` makes its clients at startup, whether views are written or not.
    // Materialized views are collections of this shard, so they are read from it, not the router.
    let auto_embedding =
        mongod::AutoEmbeddingClients::new(&options, embedding::writer_connections(view_settings)).or_crash("failed to bootstrap");
    let views = embedder.clone().filter(|embedder| embedder.is_view_writer).map(|embedder| {
        if let Some(limit) = &view_settings.mv_write_rate_limit_rps {
            info!("com.xgen.mongot.index.mongodb.MaterializedViewWriter", &format!("MV write rate limiter configured at {} RPS", limit.0));
        }
        let access = ViewAccess {
            embedder,
            mongod: Mongod::new(auto_embedding.writer.clone()),
            store: store::Store::new(&auto_embedding.resolver),
            leases: embedding::lease::Leases::new(&auto_embedding.leases),
            limiter: embedding::RateLimiter::new(&view_settings.mv_write_rate_limit_rps),
            budget: Arc::new(embedding::budget::MemoryBudget::new(view_settings, metrics::memory_total())),
        };
        Views::new(access, replicator(Settings::of_views(&config), false))
    });
    let replicator = replicator(Settings::of_indexes(&config), true);
    let journal = journal::Journal::new(data_path);
    let indexes = Arc::new(indexes::Indexes::new(store.clone(), replicator, views, journal, last_run.builds));
    drop(indexes.report());
    let manager = if disk::replication_paused() { "noOp" } else { "normal" };
    metrics::gauge("replication.mongodb.manager", &[("type", manager)]).set(1.0);
    // `MongoDbReplicationManager` and, with auto-embedding, `MaterializedViewManager` are made.
    if manager == "normal" {
        metrics::gauge("replication.manager", &[]).set(1.0);
    }
    if embedder.is_some() {
        metrics::gauge("materializedView.replication.manager", &[]).set(1.0);
    }
    let server_state = Arc::new(server_state::ServerState {
        store: store.clone(),
        id: server_id,
        name: config.server.name.clone(),
        topology: topology.clone(),
        quarantined: last_run.quarantined,
        started: false.into(),
        ready: false.into(),
    });
    let metadata = Arc::new(MetadataUpdater {
        server_id,
        store: store.clone(),
        indexes: indexes.clone(),
        server_state: server_state.clone(),
        metadata: metadata_clients.clone(),
        first_run: tokio::sync::Notify::new(),
    });
    let grpc_tls = config.server.grpc.tls.as_ref().filter(|tls| tls.mode != TlsMode::Disabled).map(|tls| {
        fn file(file: &Option<config::FilePath>) -> Option<&str> {
            file.as_ref().map(|file| file.0.as_str())
        }
        let ca_file = file(&tls.ca_file).filter(|_| tls.mode == TlsMode::Mtls);
        tls::server(file(&tls.certificate_key_file).unwrap_or_default(), file(&tls.certificate_key_file_password_file), ca_file)
            .or_crash("Failed to initialize SSL key manager")
    });
    let grpc_listener = bind(&config.server.grpc.address).await.or_crash("failed to bootstrap");
    let health_address = config.health_check.as_ref().and_then(|health| health.address.as_deref()).unwrap_or("localhost:8080");
    let health_listener = bind(health_address).await.or_crash("failed to start health check server");
    let period = Duration::from_secs(if config.list_all_indexes_for_testing { 2 } else { 30 });
    let admission = &advanced.search_query_admission_control;
    let bulkhead = bulkhead::Bulkhead::new(
        admission.thread_pool_size_multiplier.0,
        if admission.virtual_queue_capacity { 0.0 } else { admission.queue_capacity_multiplier.0 },
        std::thread::available_parallelism().map_or(1, usize::from),
    );
    let app = Arc::new(App {
        health: health::Health::new().await,
        store: store.clone(),
        indexes: indexes.clone(),
        topology: topology.clone(),
        mongod_version,
        embedder,
        bulkhead,
        config,
        server_state,
        open_streams: Arc::default(),
        health_forced: false.into(),
        cursors: cursor::Cursors::default(),
    });

    let mut terminate = signal(SignalKind::terminate()).or_crash("failed to bootstrap");
    let (stop_grpc, grpc_stopped) = tokio::sync::oneshot::channel::<()>();
    // A server that had no indexes when it last ran is healthy from the first command on.
    if last_run.indexes == 0 {
        app.health.set_healthy(true).await;
    }
    let updater = panics::spawn("community metadata updater failed", metadata.clone().run(period));
    // As in the reference, the first metadata run comes before the first command: an index
    // created right after startup is then reported one period later, not two.
    drop(tokio::time::timeout(FIRST_RUN_WAIT, metadata.first_run.notified()).await);
    let grpc = tokio::spawn(server::serve_grpc(app.clone(), grpc_listener, grpc_tls, async { drop(grpc_stopped.await) }));
    let health_server = app.clone();
    let mut config_monitor = panics::spawn("failed to update config", indexes::monitor::run(indexes, store, topology, metadata_clients));
    let background = [
        updater,
        panics::spawn("failed to kill idle cursors", sweep_cursors(app.clone())),
        panics::spawn("failed to update config", follow_indexes(app.clone(), last_run.indexes)),
        tokio::spawn(async move { drop(server::serve_http(health_server, health_listener).await) }),
        topology_monitor,
        disk,
        memory,
    ];
    terminate.recv().await;

    info!("com.xgen.mongot.util.Shutdown", "Received shutdown signal. Shutting down.");
    app.health.enter_terminal_state().await;
    info!("com.xgen.mongot.server.grpc.GrpcStreamingServer", "Shutting down gRPC server.");
    // New calls are refused as unavailable while the open streams finish, for up to a minute.
    let streams_closed = async {
        while Arc::strong_count(&app.open_streams) > 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    drop(tokio::time::timeout(GRPC_DRAIN, streams_closed).await);
    drop(stop_grpc);
    grpc.abort();
    metrics.iter().chain(&ftdc).for_each(tokio::task::JoinHandle::abort);
    app.server_state.mark_shutdown().await;
    // The catalog starts no build any more, and no replication task outlives the runtime: one that
    // runs on while the runtime stops panics on its next timer.
    config_monitor.abort();
    drop((&mut config_monitor).await);
    app.indexes.shutdown().await;
    info!("com.xgen.mongot.monitor.PeriodicDiskMonitor", "Stopping periodic disk monitoring.");
    background.iter().for_each(tokio::task::JoinHandle::abort);
    // 128 + SIGTERM, the exit code of a JVM that ran its shutdown hooks.
    ExitCode::from(143)
}

/// Starts the Prometheus endpoint, unless the config leaves it out or turns it off.
async fn start_metrics(config: &Config) -> Option<tokio::task::JoinHandle<()>> {
    let metrics = config.metrics.as_ref()?;
    if !metrics.enabled {
        info!(BOOTSTRAP, "Not starting Prometheus endpoint since it was explicitly disabled");
        return None;
    }
    let tls = metrics.tls.as_ref().map(|tls| {
        let password_file = tls.certificate_key_file_password_file.as_ref().map(|file| file.0.as_str());
        tls::server(&tls.certificate_key_file.0, password_file, Some(&tls.ca_file.0)).or_crash("failed to bootstrap")
    });
    metrics::gauge("metrics.tls.enabled", &[]).set(f64::from(u8::from(tls.is_some())));
    let protocol = if tls.is_some() { "mTLS" } else { "HTTP" };
    info!(BOOTSTRAP, &format!("Starting Prometheus endpoint over {protocol}"), "address" => metrics.address);
    let listener = bind(metrics.address.as_deref().unwrap_or("localhost:9946")).await.or_crash("failed to bootstrap");
    drop(metrics::scrapes());
    let scrape = || async { ([("content-type", "text/plain; version=0.0.4; charset=utf-8")], metrics::scrape()) };
    let router = axum::Router::new().route("/metrics", axum::routing::get(scrape));
    // tonic's server speaks HTTP/1.1 too, and brings the TLS that axum's lacks.
    let mut server = tonic::transport::Server::builder().accept_http1(true);
    if let Some(tls) = tls {
        server = server.tls_config(tls).or_crash("failed to bootstrap");
    }
    let incoming = tonic::transport::server::TcpIncoming::from(listener);
    Some(tokio::spawn(async move { drop(server.add_routes(router.into()).serve_with_incoming(incoming).await) }))
}

/// The socket address of a `host:port` setting.
fn resolve(address: &str) -> Result<SocketAddr, String> {
    // The text is Java's rendering of an unresolved InetSocketAddress.
    let (host, port) = address.rsplit_once(':').unwrap_or((address, ""));
    let resolved = address.to_socket_addrs().ok().and_then(|mut addresses| addresses.next());
    resolved.ok_or_else(|| format!("could not resolve address: {host}/<unresolved>:{port}"))
}

/// Binds `address`, waiting up to a minute for another process to release it.
async fn bind(address: &str) -> Result<TcpListener, Box<dyn std::error::Error>> {
    let address = resolve(address)?;
    for _ in 1..BIND_ATTEMPTS {
        match TcpListener::bind(address).await {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => tokio::time::sleep(Duration::from_secs(1)).await,
            result => return Ok(result?),
        }
    }
    Ok(TcpListener::bind(address).await?)
}

/// `BulkheadCommandExecutor`: the query executor the admission control settings select.
fn log_executor(control: &config::AdmissionControl) {
    let cpus = std::thread::available_parallelism().map_or(1.0, |cpus| f64::from(u32::try_from(cpus.get()).unwrap_or(1)));
    let scaled = |multiplier: f64| (multiplier * cpus).ceil().max(1.0);
    let (pool, queue) = (control.thread_pool_size_multiplier.0, control.queue_capacity_multiplier.0);
    let text = match (pool > 0.0, queue > 0.0, control.virtual_queue_capacity) {
        (false, ..) => "Bulkhead executor configured: mode=UNBOUNDED_CACHING".to_owned(),
        (true, true, false) => format!(
            "Regular blocking bulkhead executor configured: mode=FIXED_POOL_BOUNDED_QUEUE, poolSize={}, queueCapacity={}",
            scaled(pool),
            scaled(queue)
        ),
        (true, true, true) => format!(
            "Regular blocking bulkhead executor configured: mode=FIXED_POOL_UNBOUNDED_QUEUE, poolSize={}, virtualQueueCapacity={}",
            scaled(pool),
            scaled(queue)
        ),
        (true, false, _) => format!(
            "Regular blocking bulkhead executor configured: mode=FIXED_POOL_UNBOUNDED_QUEUE, poolSize={}, virtualQueueCapacity=not configured",
            scaled(pool)
        ),
    };
    info!("com.xgen.mongot.server.executors.BulkheadCommandExecutor", &text);
}

/// `idle-cursor-killer`: kills the cursors nobody used for the configured idle time, and with them
/// the old segments of an index that only they still read.
async fn sweep_cursors(app: Arc<App>) {
    let (idle, rate) = app.config.idle_cursors();
    loop {
        tokio::time::sleep(rate).await;
        app.cursors.sweep(idle, &app.indexes.serving());
    }
}

/// Turns the server healthy as soon as the indexes of the last run are initialized, and once a
/// second kills the cursors on an index that was dropped or replaced, which would keep it in memory.
async fn follow_indexes(app: Arc<App>, journaled: usize) {
    loop {
        let initialized = journaled == 0 || app.indexes.replication_initialized();
        if initialized && !app.health.is_healthy() && !app.health_forced.load(std::sync::atomic::Ordering::Relaxed) {
            app.health.set_healthy(true).await;
        }
        app.cursors.sweep(Duration::MAX, &app.indexes.serving());
        // The reference looks every second, which delays the first query after a restart.
        tokio::time::sleep(if initialized { Duration::from_secs(1) } else { Duration::from_millis(10) }).await;
    }
}
