use bson::doc;
use rstest::rstest;

use super::*;

fn base() -> Document {
    doc! {
        "syncSource": {"replicaSet": {"hostAndPort": ["a:1"], "scramAuth": {"username": "u", "passwordFile": "/p"}}},
        "storage": {"dataPath": "/data"},
        "server": {"grpc": {"address": "localhost:27028"}},
    }
}

/// `base()` with `value` put at the dotted `path`.
fn with(path: &str, value: impl Into<Bson>) -> Document {
    let mut document = base();
    let (parents, leaf) = path.rsplit_once('.').unwrap_or(("", path));
    let mut current = &mut document;
    for segment in parents.split('.').filter(|s| !s.is_empty()) {
        let child = current.entry(segment.to_owned()).or_insert_with(|| doc! {}.into());
        current = child.as_document_mut().unwrap();
    }
    current.insert(leaf, value);
    document
}

#[rstest]
#[case(base(), "a:1")]
#[case(with("syncSource.router", doc! {"hostAndPort": "r:2", "scramAuth": {"username": "u", "passwordFile": "/p"}}), "r:2")]
fn the_catalog_is_read_through_the_router_when_there_is_one(#[case] document: Document, #[case] host: &str) {
    let (config, _) = parse(&document).unwrap();
    assert_eq!(config.sync_source.catalog().host_and_port, [host]);
}

#[test]
fn the_minimal_config_gets_the_defaults() {
    let (config, unknown) = parse(&base()).unwrap();
    assert!(unknown.is_empty());
    assert!(config.advanced_configs.ftdc.enabled);
    assert_eq!(config.advanced_configs.disk_monitor.crash_threshold, Fraction(0.95));
    assert_eq!(config.sync_source.replica_set.host_and_port, ["a:1"]);
}

#[rstest]
#[case(with("storage.dataPath", Bson::Null), "\"storage.dataPath\" is required")]
#[case(with("metrics.enabled", "yes"), "\"metrics.enabled\" must be a boolean")]
#[case(with("server.grpc.tls.mode", "ssl"), "\"server.grpc.tls.mode\" must be one of [DISABLED, MTLS, TLS]")]
#[case(with("server.grpc.tls.mode", "tls"), "\"server.grpc.tls\" certificateKeyFile is required when tls is enabled")]
#[case(
    with("syncSource.replicationReader.readPreference", "SECONDARY"),
    "\"syncSource.replicationReader.readPreference\" must be one of [nearest, primary, primaryPreferred, secondary, secondaryPreferred]"
)]
#[case(with("syncSource.replicationReader", doc! {"readPreference": "primary", "tagSets": [[{"name": "a", "value": "b"}]]}), "\"syncSource.replicationReader\" tagSets must be empty or null when readPreference is PRIMARY")]
#[case(with("syncSource.replicaSet.x509", doc! {}), "\"syncSource\" Exactly one authentication mechanism must be used (x509 or scram)")]
#[case(with("syncSource.replicaSet.srvHost", "h"), "\"syncSource\" HostAndPorts and SrvHost are mutually exclusive")]
#[case(with("syncSource.replicaSet.hostAndPort", Vec::<Bson>::new()), "\"syncSource\" HostAndPorts or SrvHost must be specified")]
#[case(with("syncSource.replicaSet.scramAuth.tls", doc! {"caFile": "/ca"}), "\"syncSource\" tls must be enabled when caFile is configured")]
#[case(with("syncSource.replicaSet.scramAuth.tls", doc! {"enabled": true, "tlsCertificateKeyFilePasswordFile": "/p"}), "\"syncSource\" tlsCertificateKeyFile is required when tlsCertificateKeyFilePasswordFile is provided")]
#[case(with("syncSource.replicaSet.oidc", doc! {}), "\"syncSource.replicaSet.oidc\" is not supported in the COMMUNITY edition")]
#[case(with("server.name", " "), "\"server\" server name must not be blank")]
#[case(with("server.name", "a b"), "\"server\" server name must only contain alphanumeric characters, periods, hyphens and underscores")]
#[case(
    with("advancedConfigs.diskMonitor.crashThreshold", 1.5),
    "\"advancedConfigs.diskMonitor.crashThreshold\" must be within bounds [0.0..1.0]"
)]
#[case(with("advancedConfigs.diskMonitor", doc! {"pauseInitialSyncThreshold": 0.7, "resumeInitialSyncThreshold": 0.75}), "\"advancedConfigs.diskMonitor\" pauseInitialSyncThreshold must be greater than or equal to resumeInitialSyncThreshold")]
#[case(with("advancedConfigs.ftdc", doc! {"directorySizeMb": 10, "fileSizeMb": 10}), "\"advancedConfigs.ftdc\" directorSizeMb must be greater than fileSizeMb")]
#[case(with("durability.commitIntervalMs", 0), "\"durability.commitIntervalMs\" must be positive")]
#[case(with("advancedConfigs.searchQueryAdmissionControl.threadPoolSizeMultiplier", -1.0), "\"advancedConfigs.searchQueryAdmissionControl.threadPoolSizeMultiplier\" cannot be negative")]
#[case(with("metrics", doc! {"enabled": true, "tls": {"certificateKeyFile": "c\0", "caFile": "/ca"}}), "\"metrics.tls.certificateKeyFile\" could not parse as path: Nul character not allowed")]
#[case(with("metrics", doc! {"enabled": true, "tls": {"certificateKeyFile": "", "caFile": "/ca"}}), "\"metrics.tls\" certificateKeyFile must not be empty")]
#[case(with("metrics", doc! {"enabled": true, "tls": {"certificateKeyFile": "/c"}}), "\"metrics.tls.caFile\" is required")]
#[case(with("tracing.otlp", doc! {"endpoint": "https://h:1", "caFile": "/ca"}), "unrecognized field \"caFile\". Expected fields are: caCertificateFile, endpoint")]
#[case(with("syncSource.replicaSet.oidc", doc! {"environment": "custom", "tokenEndpoint": "https://idp/token", "clientId": "c", "clientSecretFile": "/s", "idpCaFile": "/ca", "tls": {"caFile": "/ca"}, "clientSecret": "x"}), "\"syncSource.replicaSet.oidc\" unrecognized field \"clientSecret\". Expected fields are: audience, clientId, clientSecretFile, environment, idpCaFile, resource, scope, tls, tokenEndpoint")]
fn invalid_configs_are_rejected_with_the_reference_text(#[case] document: Document, #[case] message: &str) {
    assert_eq!(parse(&document).unwrap_err().to_string(), message);
}

#[test]
fn unknown_fields_are_collected_in_read_order() {
    let mut document = with("storage.compress", true);
    document.insert("healthCheck", doc! {"port": 1});
    document.insert("colour", "blue");
    let (_, unknown) = parse(&document).unwrap();
    let texts: Vec<String> = unknown.iter().map(ToString::to_string).collect();
    assert_eq!(
        texts,
        [
            "\"storage\" unrecognized field \"compress\". Expected fields are: dataPath",
            "\"healthCheck\" unrecognized field \"port\". Expected fields are: address",
            "unrecognized field \"colour\". Expected fields are: advancedConfigs, durability, embedding, healthCheck, logging, metrics, server, storage, syncSource, tracing",
        ]
    );
}

#[rstest]
#[case("", "no document at root level: null")]
#[case("just-a-string\n", "no document at root level: just-a-string")]
fn the_root_must_be_a_mapping(#[case] yaml: &str, #[case] message: &str) {
    assert_eq!(from_yaml(yaml).unwrap_err().to_string(), message);
}
