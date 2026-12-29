use super::*;
use crate::model::Generation;

#[test]
fn meters_render_as_micrometer_shows_them() {
    count("test.someCounter", &[("retry", "false"), ("a", "b")]);
    counter("test.someCounter", &[("a", "b"), ("retry", "false")]).inc();
    gauge_in("bytes", "test.some-gauge", &[]).set(1e7);
    timer("test.someTimer", "seconds", &[], Quantiles::Shown).record(Duration::from_secs(2));
    histogram("test.sizes", &[], &[10.0]).record(7);
    let text = render();
    for line in [
        "# TYPE mongot_test_someCounter_total counter\nmongot_test_someCounter_total{a=\"b\",retry=\"false\"} 2.0\n",
        "# TYPE mongot_test_some_gauge_bytes gauge\nmongot_test_some_gauge_bytes 1.0E7\n",
        "# TYPE mongot_test_someTimer_seconds summary\nmongot_test_someTimer_seconds{timeUnit=\"seconds\",quantile=\"0.5\"} ",
        "mongot_test_someTimer_seconds_count{timeUnit=\"seconds\"} 1\nmongot_test_someTimer_seconds_sum{timeUnit=\"seconds\"} 2.0\n",
        "# TYPE mongot_test_someTimer_seconds_max gauge\nmongot_test_someTimer_seconds_max{timeUnit=\"seconds\"} 2.0\n",
        "mongot_test_sizes_bucket{le=\"10.0\"} 1\nmongot_test_sizes_bucket{le=\"+Inf\"} 1\nmongot_test_sizes_count 1\nmongot_test_sizes_sum 7.0\n",
    ] {
        assert!(text.contains(line), "{line} is not in\n{text}");
    }
}

#[test]
fn samples_name_meters_as_the_reference_does_in_ftdc() {
    count("test.ftdcCounter", &[("b", "2"), ("a", "1")]);
    timer("test.ftdcTimer", "seconds", &[], Quantiles::Shown).record(Duration::from_millis(500));
    let sample = sample();
    assert_eq!(sample.get_f64("mongot,test.ftdcCounter.[tag(a=1),tag(b=2)]").unwrap(), 1.0);
    let timer = "mongot,test.ftdcTimer.[tag(timeUnit=seconds)]";
    assert_eq!(sample.get_i64(format!("{timer}.count")).unwrap(), 1);
    assert_eq!(sample.get_f64(format!("{timer}.meanTimeSeconds")).unwrap(), 0.5);
    assert!(sample.contains_key(format!("{timer}.percentiles.99th")));
}

#[test]
fn a_tag_can_be_forgotten_and_a_gauge_held() {
    let gauge = gauge("test.held", &[("index", "gone")]);
    drop(gauge.hold());
    let held = gauge.hold();
    assert!(render().contains("mongot_test_held{index=\"gone\"} 1.0\n"));
    drop(held);
    forget("index", "gone");
    assert_eq!(gauge.get(), 0.0);
    assert!(!render().contains("test_held"));
}

#[test]
fn the_process_and_the_machine_are_measured() {
    system::start(std::path::Path::new("/tmp"));
    let text = render();
    let value = |name: &str| {
        let line = text.lines().find(|line| line.starts_with(&format!("mongot_{name}")) && !line.starts_with('#'));
        line.and_then(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
    };
    for name in [
        "system_process_residentMemory_bytes",
        "system_memory_phys_total_bytes",
        "system_disk_space_data_path_free_bytes",
        "process_cpu_time_ns_total",
    ] {
        assert!(value(name).is_some_and(|value| value > 0.0), "{name}");
    }
    assert!(value("process_cpu_usage").is_some_and(|usage| (0.0..=1.0).contains(&usage)));
}

/// What the Java mongot 1.80.0 showed on `/metrics` after queries of every kind, with a search, a
/// vector and an auto-embedding index: name, type and tags per line.
const REFERENCE: &str = include_str!("../../tests/metrics/reference.txt");

/// Meters that the reference has too, but only shows once something happened that the recording
/// does not have. Other tests may make them appear here.
const ONLY_AFTER_AN_EVENT: [&str; 8] = [
    "mongot_indexManagement_commandFailures_total",
    "mongot_initialSyncManager_fsyncError_total",
    "mongot_materializedViewWriter_",
    "mongot_mongoClient_auth_handshakeFailure_total",
    "mongot_replicationIndexManager_",
    "mongot_replicationOptimeUpdaterError_total",
    "mongot_search_metrics_searchCommandInternalFailures_total",
    "mongot_search_metrics_vectorSearchCommandInternalFailures_total",
];

/// Meters that the code that uses them makes, outside this module. The comparison of a running
/// mongot with the reference covers them.
const MADE_WHERE_USED: [&str; 15] = [
    "mongot_build_version",
    "mongot_indexManagement_commandLatency_seconds",
    "mongot_initialsync_dispatcher_syncSource_total",
    "mongot_materializedView_replication_manager",
    "mongot_materializedViewWriter_bulkWriteNumDocs",
    "mongot_materializedViewWriter_bulkWritePayloadSize",
    "mongot_metrics_tls_enabled",
    "mongot_mongodb_version",
    "mongot_replicationOptimeUpdaterError_total",
    "mongot_replication_manager",
    "mongot_replication_mongodb_manager",
    "mongot_sourceCollectionCountUpdaterError_total",
    "mongot_system_disk_monitor",
    "mongot_tracing_enabled",
    "mongot_embedding_materializedView_collectionResolver_",
];

/// The tables of the meters of the reference that are not shown, as operators read them.
const NOT_SHOWN: &str = include_str!("../../../../docs/metrics.md");

#[test]
fn our_meters_have_the_names_types_and_tags_of_the_reference() {
    let _held = record_every_kind();
    let reference: std::collections::HashMap<&str, &str> = REFERENCE.lines().filter_map(|line| line.split_once(' ')).collect();
    let described = registry::describe();
    let ours: Vec<_> = described.iter().filter(|(name, _)| !name.starts_with("mongot_test_")).collect();
    assert!(ours.len() > 90, "{}", ours.len());
    for (name, shape) in ours {
        let expected = reference.get(name.as_str());
        let is_known = expected.is_none() && ONLY_AFTER_AN_EVENT.iter().any(|known| name.starts_with(known));
        assert!(is_known || expected == Some(&shape.as_str()), "{name} {shape}, not {expected:?}");
    }
}

#[test]
fn a_scrape_shows_the_scrapes_before_it() {
    let before = scrapes().count();
    drop(scrape());
    assert!(scrapes().count() > before);
    assert!(scrape().contains("mongot_prometheus_server_scraping_timer_seconds_count{timeUnit=\"milliseconds\"} "));
}

#[test]
fn every_reference_meter_is_shown_or_listed_in_the_docs() {
    let _held = record_every_kind();
    server::SERVER.set_pool_size(1, 1);
    // The meters of the process and the machine are made by their first update, which a reader of
    // another test may be halfway through.
    drop(render());
    system::update_now();
    let mut shown: std::collections::HashSet<String> = registry::describe().into_iter().map(|(name, _)| name).collect();
    let names: Vec<&str> = REFERENCE.lines().filter_map(|line| line.split(' ').next()).collect();
    shown.extend(names.iter().filter(|name| MADE_WHERE_USED.iter().any(|made| name.starts_with(made))).map(|name| (*name).to_owned()));
    let first_columns = NOT_SHOWN.lines().filter(|line| line.starts_with("| `")).filter_map(|line| line.split(" | ").next());
    let listed: Vec<&str> = first_columns.flat_map(|names| names.split('`').skip(1).step_by(2)).collect();
    let covers = |item: &str, name: &str| item.strip_suffix('*').map_or(name == item, |prefix| name.starts_with(prefix));
    let is_listed = |name: &str| listed.iter().any(|item| covers(item, name.trim_start_matches("mongot_")));
    let wrong: Vec<&&str> = names.iter().filter(|name| shown.contains(**name) == is_listed(name)).collect();
    assert!(wrong.is_empty(), "shown and listed, or neither: {wrong:#?}");
    for item in listed {
        assert!(names.iter().any(|name| covers(item, name.trim_start_matches("mongot_"))), "{item} is not in the reference");
    }
}

/// Makes the meters that show once something of every kind happened, and gives what must live
/// while they are read.
fn record_every_kind() -> Box<dyn std::any::Any> {
    start(std::path::Path::new("/tmp"));
    drop(scrapes());
    // Own ids, because the meters of an index go when it is dropped, also while another test reads.
    let id = || bson::oid::ObjectId::new().to_hex();
    let index = index::IndexMeters::new(&id(), Generation::default(), "search");
    let vector_index = index::IndexMeters::new(&id(), Generation::default(), "vector_search");
    index.progress.observe_id(crate::model::Status::InitialSync, &bson::Bson::Int32(1));
    index.progress.observe_id(crate::model::Status::Steady, &bson::Bson::Int32(1));
    index.set_embedded_roots(std::time::Instant::now(), || 1);
    drop(server::connection_meters("", "mongot test"));
    drop(server::connection_meters("autoEmbedding.", "mongot test"));
    let replications = [replication::Filled::Indexes, replication::Filled::Views].map(|filled| {
        let mut meters = replication::Replication::new(filled, "vector_search_auto_embedding", None);
        meters.enter(replication::Stage::SteadyState);
        meters.start_sync(true, false).finish();
        meters.count_failure(&crate::replication::mongod::Failure::Dropped);
        meters
    });
    embedding::register(&["voyage-4"]);
    let mut request = embedding::Request::new("voyage-4", embedding::Workload::CollectionScan, 2);
    request.failed(Some(429));
    let started = request.attempt();
    request.answered(started, 10);
    request.finish(true);
    let leases = "embedding.leasing.stats.leaseTableCollection";
    assert_eq!(futures::executor::block_on(embedding::stored(leases, "getLease", async { Ok::<(), ()>(()) })), Ok(()));
    let views = "materializedViewWriter.materializedViewCollection";
    assert_eq!(futures::executor::block_on(embedding::stored(views, "materializedViewBulkWrite", async { Err::<(), ()>(()) })), Err(()));
    commands::record_by_index_size(std::time::Instant::now(), 1e9, Some(crate::definition::Quantization::None), false);
    let listed = metadata::timed("indexCatalog", "list", async { Ok(()) });
    assert!(futures::executor::block_on(listed).is_ok());
    drop(view_writes::ViewWrites::new(replication::Phase::InitialSync, "vector_search_auto_embedding"));
    let view = view::ViewMeters::new(&id(), 0, "view-1-0", "vector_search_auto_embedding");
    view.progress.observe_id(crate::model::Status::InitialSync, &bson::Bson::Int32(1));
    view.progress.observe_id(crate::model::Status::Steady, &bson::Bson::Int32(1));
    index.set_resolution("matview-1-u0", "view-1-0", Ok(()));
    Box::new((index, vector_index, replications, view))
}

/// A reading while another one runs the updates waits for them, rather than showing the meters
/// as they were before.
#[test]
fn a_reading_during_an_update_shows_the_updated_meters() {
    let slow = gauge("test.slowlyUpdated", &[]);
    let updated = slow.clone();
    before_reading(Duration::from_secs(3600), move || {
        std::thread::sleep(Duration::from_millis(300));
        updated.set(1.0);
    });
    let first = std::thread::spawn(render);
    std::thread::sleep(Duration::from_millis(100));
    assert!(render().contains("mongot_test_slowlyUpdated 1.0\n"));
    assert!(first.join().is_ok());
}
