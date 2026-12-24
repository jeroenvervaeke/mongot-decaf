//! The command line of `mongot_community` and the config values it sets.

use std::path::PathBuf;

use bson::{Bson, Document};
use clap::error::{ContextKind, ErrorKind};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};

use crate::bsonx::{Context, ParseError};

/// Every option that sets a config key: its name, the key's path and how its value is read,
/// in the order `CliOptionRegistry.traverse` visits them. `not` is a flag that sets `false`.
const OPTIONS: &str = "\
serverName server.name text
serverGrpcAddress server.grpc.address text
serverGrpcTlsMode server.grpc.tls.mode text
serverGrpcTlsCertificateKeyFile server.grpc.tls.certificateKeyFile text
serverGrpcTlsCertificateKeyFilePasswordFile server.grpc.tls.certificateKeyFilePasswordFile text
serverGrpcTlsCaFile server.grpc.tls.caFile text
replicaSetHostPorts syncSource.replicaSet.hostAndPort list
replicaSetSrvHost syncSource.replicaSet.srvHost text
replicaSetScramAuthSource syncSource.replicaSet.scramAuth.authSource text
replicaSetScramAuthUsername syncSource.replicaSet.scramAuth.username text
replicaSetScramAuthPasswordFile syncSource.replicaSet.scramAuth.passwordFile text
replicaSetScramAuthTlsEnabled syncSource.replicaSet.scramAuth.tls.enabled flag
replicaSetScramAuthTlsCertificateKeyFile syncSource.replicaSet.scramAuth.tls.tlsCertificateKeyFile text
replicaSetScramAuthTlsCertificateKeyFilePasswordFile syncSource.replicaSet.scramAuth.tls.tlsCertificateKeyFilePasswordFile text
replicaSetScramAuthTlsCaFile syncSource.replicaSet.scramAuth.tls.caFile text
replicaSetX509TlsCertificateKeyFile syncSource.replicaSet.x509.tlsCertificateKeyFile text
replicaSetX509TlsCertificateKeyFilePasswordFile syncSource.replicaSet.x509.tlsCertificateKeyFilePasswordFile text
replicaSetX509CaFile syncSource.replicaSet.x509.caFile text
routerHostPorts syncSource.router.hostAndPort list
routerSrvHost syncSource.router.srvHost text
routerScramAuthSource syncSource.router.scramAuth.authSource text
routerScramAuthUsername syncSource.router.scramAuth.username text
routerScramAuthPasswordFile syncSource.router.scramAuth.passwordFile text
routerScramAuthTlsEnabled syncSource.router.scramAuth.tls.enabled flag
routerScramAuthTlsCertificateKeyFile syncSource.router.scramAuth.tls.tlsCertificateKeyFile text
routerScramAuthTlsCertificateKeyFilePasswordFile syncSource.router.scramAuth.tls.tlsCertificateKeyFilePasswordFile text
routerScramAuthTlsCaFile syncSource.router.scramAuth.tls.caFile text
routerX509TlsCertificateKeyFile syncSource.router.x509.tlsCertificateKeyFile text
routerX509TlsCertificateKeyFilePasswordFile syncSource.router.x509.tlsCertificateKeyFilePasswordFile text
routerX509CaFile syncSource.router.x509.caFile text
replicationReaderReadPreference syncSource.replicationReader.readPreference text
replicationReaderTagSets syncSource.replicationReader.tagSets json
storageDataPath storage.dataPath text
enableMetrics metrics.enabled flag
metricsAddress metrics.address text
metricsTlsCertificateKeyFile metrics.tls.certificateKeyFile text
metricsTlsCertificateKeyFilePasswordFile metrics.tls.certificateKeyFilePasswordFile text
metricsTlsCaFile metrics.tls.caFile text
healthCheckAddress healthCheck.address text
loggingVerbosity logging.verbosity text
logPath logging.logPath text
embeddingProviderEndpoint embedding.providerEndpoint text
embeddingQueryKeyFile embedding.queryKeyFile text
embeddingIndexingKeyFile embedding.indexingKeyFile text
isAutoEmbeddingViewWriter embedding.isAutoEmbeddingViewWriter flag
indexingLuceneFieldLimit advancedConfigs.indexing.lucene.fieldLimit int
indexingLuceneRefreshIntervalMs advancedConfigs.indexing.lucene.refresh.intervalMs int
indexingLuceneMergeBudgetMb advancedConfigs.indexing.lucene.mergePolicy.tiered.vectorMergePolicy.mergeBudgetMb int
indexingLuceneMergeMaxThreadCount advancedConfigs.indexing.lucene.mergeScheduler.concurrent.maxThreadCount int
queryingLuceneMaxClauseLimit advancedConfigs.querying.lucene.maxClauseLimit int
queryingLuceneVectorFloorSegmentMB advancedConfigs.querying.lucene.vectorFloorSegmentMB real
replicationMongodbNumConcurrentInitialSyncs advancedConfigs.replication.mongodb.numConcurrentInitialSyncs int
replicationMongodbNumConcurrentChangeStreams advancedConfigs.replication.mongodb.numConcurrentChangeStreams int
replicationMongodbNumIndexingThreads advancedConfigs.replication.mongodb.numIndexingThreads int
replicationMongodbNumConcurrentSynonymSyncs advancedConfigs.replication.mongodb.numConcurrentSynonymSyncs int
autoEmbeddingMatViewNumConcurrentChangeStreams advancedConfigs.autoEmbedding.materializedView.numConcurrentChangeStreams int
autoEmbeddingMatViewNumIndexingThreads advancedConfigs.autoEmbedding.materializedView.numIndexingThreads int
autoEmbeddingMatViewNumEmbeddingThreads advancedConfigs.autoEmbedding.materializedView.numEmbeddingThreads int
autoEmbeddingMatViewNumConcurrentInitialSyncs advancedConfigs.autoEmbedding.materializedView.numConcurrentInitialSyncs int
autoEmbeddingMatViewWriterMaxConnections advancedConfigs.autoEmbedding.materializedView.matViewWriterMaxConnections int
autoEmbeddingMatViewWriteRateLimitRps advancedConfigs.autoEmbedding.materializedView.mvWriteRateLimitRps int
autoEmbeddingMatViewProviderRpsLimit advancedConfigs.autoEmbedding.materializedView.embeddingProviderRpsLimit int
noFtdc advancedConfigs.ftdc.enabled not
ftdcDirectorySizeMb advancedConfigs.ftdc.directorySizeMb int
ftdcFileSizeMb advancedConfigs.ftdc.fileSizeMb int
ftdcCollectionPeriodMs advancedConfigs.ftdc.collectionPeriodMillis int";

pub const VERSION: &str = "1.80.0";

/// What the command line asks the server to do.
#[derive(Debug, Default)]
pub struct Cli {
    pub config: Option<PathBuf>,
    pub list_all_indexes_for_testing: bool,
    /// Asks the health endpoint of a running server instead of starting one. Java mongot has no
    /// such option; the image's HEALTHCHECK uses it, as the image has no HTTP client.
    pub health_check: bool,
    pub test_overrides: Option<PathBuf>,
    /// Config values by dot-delimited path.
    pub values: Vec<(&'static str, Bson)>,
}

/// Reads the arguments after the program name. `Err` is the text of `--help`, `--version` or a
/// usage error, with whether it goes to stderr; the reference exits 0 for all three.
pub fn parse(args: &[String]) -> Result<Cli, (String, bool)> {
    let path = || value_parser!(PathBuf);
    let mut command = Command::new("mongot_community")
        .no_binary_name(true)
        .version(VERSION)
        .arg(Arg::new("config").long("config").value_parser(path()))
        .arg(option("internalListAllIndexesForTesting", "flag").hide(true))
        .arg(option("internalHealthCheck", "flag").hide(true))
        .arg(Arg::new("internalTestOverrides").long("internalTestOverrides").hide(true).value_parser(path()));
    for (name, _, kind) in options() {
        command = command.arg(option(name, kind));
    }
    let matches = command.try_get_matches_from(args).map_err(|error| {
        let argument = error.get(ContextKind::InvalidArg).map(ToString::to_string).unwrap_or_default();
        let index = args.iter().position(|a| *a == argument).unwrap_or_default();
        match error.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => (error.to_string(), false),
            // picocli's words for an option and for a positional argument it does not know.
            ErrorKind::UnknownArgument if argument.starts_with("--") => (format!("Unknown option: '{argument}'"), true),
            ErrorKind::UnknownArgument => (format!("Unmatched argument at index {index}: '{argument}'"), true),
            _ => (error.to_string(), true),
        }
    })?;
    Ok(Cli {
        config: matches.get_one("config").cloned(),
        list_all_indexes_for_testing: matches.get_one("internalListAllIndexesForTesting") == Some(&true),
        health_check: matches.get_one("internalHealthCheck") == Some(&true),
        test_overrides: matches.get_one("internalTestOverrides").cloned(),
        values: options().filter_map(|(name, path, kind)| Some((path, value(&matches, name, kind)?))).collect(),
    })
}

/// `ConfigSpliceUtil.splice`: writes every command line value into the config document. A key
/// may come from the file or from the command line, not from both.
pub fn splice(config: &mut Document, values: &[(&str, Bson)]) -> Result<(), ParseError> {
    for (path, value) in values {
        let (parents, leaf) = path.rsplit_once('.').unwrap_or(("", path));
        let mut current = &mut *config;
        let mut walked = Vec::new();
        for segment in parents.split('.').filter(|s| !s.is_empty()) {
            walked.push(segment);
            let child = current.entry(segment.to_owned()).or_insert_with(|| Document::new().into());
            current = child.as_document_mut().ok_or_else(|| {
                ParseError::plain(format!(
                    "{} is set by the config file and is not an object, so the CLI value for {path} cannot be merged",
                    walked.join(".")
                ))
            })?;
        }
        if current.contains_key(leaf) {
            let both = "cannot be set both in the config file and on the command line";
            return Err(Context::root().child(path).error(both));
        }
        current.insert(leaf, value.clone());
    }
    Ok(())
}

fn options() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    OPTIONS.lines().filter_map(|line| {
        let mut words = line.split(' ');
        Some((words.next()?, words.next()?, words.next()?))
    })
}

fn option(name: &'static str, kind: &str) -> Arg {
    let arg = Arg::new(name).long(name);
    match kind {
        // As in picocli, a flag takes a value only when it is attached with `=`.
        "flag" | "not" => arg.num_args(0..=1).require_equals(true).default_missing_value("true").value_parser(value_parser!(bool)),
        "int" => arg.value_parser(value_parser!(i32)),
        "real" => arg.value_parser(value_parser!(f64)),
        "list" => arg.action(ArgAction::Append),
        "json" => arg.value_parser(|text: &str| serde_json::from_str::<Vec<serde_json::Value>>(text)),
        _ => arg,
    }
}

fn value(matches: &ArgMatches, name: &str, kind: &str) -> Option<Bson> {
    Some(match kind {
        "flag" => Bson::Boolean(*matches.get_one(name)?),
        "not" => Bson::Boolean(!*matches.get_one::<bool>(name)?),
        "int" => Bson::Int32(*matches.get_one(name)?),
        "real" => Bson::Double(*matches.get_one(name)?),
        "list" => matches.get_many::<String>(name)?.cloned().map(Bson::String).collect::<Vec<_>>().into(),
        "json" => Bson::try_from(serde_json::Value::Array(matches.get_one::<Vec<_>>(name)?.clone())).ok()?,
        _ => Bson::String(matches.get_one::<String>(name)?.clone()),
    })
}

#[cfg(test)]
mod tests {
    use bson::{bson, doc};
    use rstest::rstest;

    use super::*;

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[rstest]
    #[case(&["--serverName=a"], "server.name", bson!("a"))]
    #[case(&["--serverName", "a"], "server.name", bson!("a"))]
    #[case(&["--enableMetrics"], "metrics.enabled", bson!(true))]
    #[case(&["--enableMetrics=false"], "metrics.enabled", bson!(false))]
    #[case(&["--noFtdc"], "advancedConfigs.ftdc.enabled", bson!(false))]
    #[case(&["--ftdcFileSizeMb=3"], "advancedConfigs.ftdc.fileSizeMb", bson!(3))]
    #[case(&["--replicaSetHostPorts=a:1", "--replicaSetHostPorts=b:2"], "syncSource.replicaSet.hostAndPort", bson!(["a:1", "b:2"]))]
    #[case(&["--replicationReaderTagSets=[[{\"name\":\"a\",\"value\":\"b\"}]]"], "syncSource.replicationReader.tagSets", bson!([[{"name": "a", "value": "b"}]]))]
    fn options_set_config_values(#[case] arguments: &[&str], #[case] path: &str, #[case] value: Bson) {
        assert_eq!(parse(&args(arguments)).unwrap().values, vec![(path, value)]);
    }

    #[rstest]
    #[case(&["--no-such-flag"], "Unknown option: '--no-such-flag'")]
    #[case(&[""], "Unmatched argument at index 0: ''")]
    fn usage_errors_read_like_picocli(#[case] arguments: &[&str], #[case] message: &str) {
        assert_eq!(parse(&args(arguments)).unwrap_err(), (message.to_owned(), true));
    }

    #[rstest]
    #[case("--help", "mongot_community")]
    #[case("--version", VERSION)]
    fn help_and_version_go_to_stdout(#[case] argument: &str, #[case] text: &str) {
        let (printed, to_stderr) = parse(&args(&[argument])).unwrap_err();
        assert!(printed.contains(text) && !to_stderr, "{printed}");
    }

    #[test]
    fn the_health_check_option_asks_instead_of_serving_and_is_not_in_the_help() {
        assert!(parse(&args(&["--config", "c.yml", "--internalHealthCheck"])).unwrap().health_check);
        assert!(!parse(&args(&["--config", "c.yml"])).unwrap().health_check);
        assert!(!parse(&args(&["--help"])).unwrap_err().0.contains("internalHealthCheck"));
    }

    #[test]
    fn splice_creates_missing_parents() {
        let mut config = doc! {"server": {"grpc": {}}};
        splice(&mut config, &[("server.grpc.address", bson!("a:1")), ("storage.dataPath", bson!("/d"))]).unwrap();
        assert_eq!(config, doc! {"server": {"grpc": {"address": "a:1"}}, "storage": {"dataPath": "/d"}});
    }

    #[rstest]
    #[case(doc! {"healthCheck": {"address": "a"}}, "\"healthCheck.address\" cannot be set both in the config file and on the command line")]
    #[case(doc! {"healthCheck": "a"}, "healthCheck is set by the config file and is not an object, so the CLI value for healthCheck.address cannot be merged")]
    fn splice_rejects_what_the_file_already_sets(#[case] mut config: Document, #[case] message: &str) {
        let error = splice(&mut config, &[("healthCheck.address", bson!("b"))]).unwrap_err();
        assert_eq!(error.to_string(), message);
    }
}
