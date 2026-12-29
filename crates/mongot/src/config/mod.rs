//! The configuration: the YAML file merged with the command line, read as the reference reads
//! it. Each section is a serde type whose fields are in the reference's read order.

pub mod cli;

use std::time::Duration;

use bson::{Bson, Document};
use serde::de::{Deserialize, Deserializer, Error};

use crate::bsonx::{self, Context, Id, ParseError};

/// Declares a config section. The optional block lists the rules that span its fields, each
/// as what is wrong and its error text; the first broken one is reported against the section.
macro_rules! section {
    ($(#[$meta:meta])* $name:ident { $($field:tt)* } $(|$section:ident| { $($broken:expr => $text:literal;)* })?) => {
        #[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields, remote = "Self")]
        $(#[$meta])*
        pub struct $name { $($field)* }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let section = Self::deserialize(deserializer)?;
                $(let $section = &section; $(if $broken { return Err(D::Error::custom($text)); })*)?
                Ok(section)
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                Self::serialize(self, serializer)
            }
        }
    };
}

/// Declares a value with a rule of its own.
macro_rules! checked {
    ($name:ident($inner:ty), $valid:expr, $message:literal) => {
        #[derive(Debug, Clone, PartialEq, serde::Serialize)]
        pub struct $name(pub $inner);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = <$inner>::deserialize(deserializer)?;
                let valid: fn(&$inner) -> bool = $valid;
                if valid(&value) { Ok(Self(value)) } else { Err(D::Error::custom($message)) }
            }
        }
    };
}

checked!(Positive(i32), |n| *n > 0, "must be positive");
checked!(FieldLimit(i32), |n| *n >= 3, "must be within bounds [3..2147483647]");
checked!(HeapPercent(i32), |n| (1..=100).contains(n), "must be between 1 and 100 (inclusive)");
checked!(PositiveReal(f64), |n| *n > 0.0, "must be positive");
checked!(Multiplier(f64), |n| *n >= 0.0, "cannot be negative");
checked!(Fraction(f64), |n| (0.0..=1.0).contains(n), "must be within bounds [0.0..1.0]");
checked!(NonEmpty(String), |s| !s.is_empty(), "cannot be empty");
checked!(FilePath(String), |s| !s.contains('\0'), "could not parse as path: Nul character not allowed");

mod advanced;
pub use advanced::*;

section!(Config {
    pub sync_source: SyncSource,
    pub storage: Storage,
    pub server: Server,
    pub metrics: Option<Metrics>,
    pub health_check: Option<HealthCheck>,
    pub logging: Option<Logging>,
    pub embedding: Option<Embedding>,
    #[serde(default)]
    pub advanced_configs: Advanced,
    pub tracing: Option<Tracing>,
    #[serde(default)]
    pub durability: Durability,
    /// `--internalListAllIndexesForTesting`: faster metadata updates, `numDocs` in list replies.
    #[serde(skip)]
    pub list_all_indexes_for_testing: bool,
});

section!(SyncSource {
    pub replica_set: Connection,
    pub router: Option<Connection>,
    pub replication_reader: Option<ReplicationReader>,
} |s| {
    s.connections().any(|c| c.scram_auth.is_some() == c.x509.is_some()) => "Exactly one authentication mechanism must be used (x509 or scram)";
    s.connections().any(|c| c.host_and_port.is_empty() && c.srv_host.is_none()) => "HostAndPorts or SrvHost must be specified";
    s.connections().any(|c| !c.host_and_port.is_empty() && c.srv_host.is_some()) => "HostAndPorts and SrvHost are mutually exclusive";
    s.connections().any(|c| c.x509.as_ref().is_some_and(|x| x.ca_file.is_none())) => "caFile must be set within x509 config";
    s.connections().any(|c| c.x509.as_ref().is_some_and(|x| x.tls_certificate_key_file.is_none())) => "tlsCertificateKeyFile is required using x509 auth";
    s.scram_tls().any(|t| !t.enabled && t.tls_certificate_key_file.is_some()) => "tls must be enabled when tlsCertificateKeyFile is configured";
    s.scram_tls().any(|t| !t.enabled && t.ca_file.is_some()) => "tls must be enabled when caFile is configured";
    s.scram_tls().any(|t| t.tls_certificate_key_file_password_file.is_some() && t.tls_certificate_key_file.is_none()) => "tlsCertificateKeyFile is required when tlsCertificateKeyFilePasswordFile is provided";
});

section!(Connection {
    pub srv_host: Option<String>,
    #[serde(deserialize_with = "one_or_many")]
    pub host_and_port: Vec<String>,
    pub x509: Option<X509>,
    pub scram_auth: Option<Scram>,
    oidc: Option<CommunityUnsupported>,
});

section!(#[serde(default)] #[derive(Default)] X509 {
    pub tls_certificate_key_file: Option<FilePath>,
    pub tls_certificate_key_file_password_file: Option<FilePath>,
    pub ca_file: Option<FilePath>,
});

section!(Scram {
    pub tls: Option<ClientTls>,
    pub auth_source: Option<NonEmpty>,
    pub username: NonEmpty,
    pub password_file: FilePath,
});

section!(#[serde(default)] #[derive(Default)] ClientTls {
    pub enabled: bool,
    pub tls_certificate_key_file: Option<FilePath>,
    pub tls_certificate_key_file_password_file: Option<FilePath>,
    pub ca_file: Option<FilePath>,
});

section!(ReplicationReader {
    pub read_preference: ReadPreference,
    #[serde(default)]
    pub tag_sets: Vec<Vec<Tag>>,
} |r| {
    r.read_preference == ReadPreference::Primary && !r.tag_sets.is_empty() => "tagSets must be empty or null when readPreference is PRIMARY";
});

section!(Tag { pub name: NonEmpty, pub value: NonEmpty });

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadPreference {
    Primary,
    PrimaryPreferred,
    Secondary,
    SecondaryPreferred,
    Nearest,
}

section!(Storage { pub data_path: FilePath });

section!(Server {
    pub grpc: Grpc,
    pub name: Option<String>,
} |s| {
    s.name.as_ref().is_some_and(|name| name.trim().is_empty()) => "server name must not be blank";
    s.name.as_ref().is_some_and(|name| name.chars().count() > 253) => "server name must be at most 253 characters";
    s.name.iter().flat_map(|name| name.chars()).any(|c| !c.is_ascii_alphanumeric() && !"._-".contains(c)) => "server name must only contain alphanumeric characters, periods, hyphens and underscores";
});

section!(Grpc { pub address: String, pub tls: Option<GrpcTls> });

section!(GrpcTls {
    pub mode: TlsMode,
    pub certificate_key_file: Option<FilePath>,
    pub certificate_key_file_password_file: Option<FilePath>,
    pub ca_file: Option<FilePath>,
} |t| {
    t.mode != TlsMode::Disabled && t.certificate_key_file.is_none() => "certificateKeyFile is required when tls is enabled";
    t.mode == TlsMode::Mtls && t.ca_file.is_none() => "caFile is required when mtls is enabled";
    t.certificate_key_file_password_file.is_some() && t.certificate_key_file.is_none() => "certificateKeyFile required when certificateKeyFilePasswordFile is set";
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum TlsMode {
    Disabled,
    Tls,
    Mtls,
}

impl<'de> Deserialize<'de> for TlsMode {
    /// Any case is accepted.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const MODES: [(&str, TlsMode); 3] = [("DISABLED", TlsMode::Disabled), ("TLS", TlsMode::Tls), ("MTLS", TlsMode::Mtls)];
        let mode = String::deserialize(deserializer)?.to_uppercase();
        let found = MODES.iter().find(|(name, _)| *name == mode);
        found.map(|(_, mode)| *mode).ok_or_else(|| D::Error::unknown_variant(&mode, &["DISABLED", "MTLS", "TLS"]))
    }
}

section!(Metrics {
    pub enabled: bool,
    pub address: Option<String>,
    pub tls: Option<MetricsTls>,
});

section!(MetricsTls {
    pub certificate_key_file: FilePath,
    pub ca_file: FilePath,
    pub certificate_key_file_password_file: Option<FilePath>,
} |t| {
    t.certificate_key_file.0.is_empty() => "certificateKeyFile must not be empty";
    t.ca_file.0.is_empty() => "caFile must not be empty";
});

section!(HealthCheck { pub address: Option<String> });

section!(Logging {
    pub verbosity: Option<String>,
    pub log_path: Option<String>,
    otlp: Option<Otlp>,
});

section!(Otlp { endpoint: String, ca_certificate_file: Option<FilePath> });

section!(Embedding {
    pub provider_endpoint: Option<String>,
    pub query_key_file: Option<FilePath>,
    pub indexing_key_file: Option<FilePath>,
    #[serde(default)]
    pub is_auto_embedding_view_writer: bool,
});

section!(Tracing {
    #[serde(default)]
    pub enabled: bool,
    search_sampling_strategy: Option<SamplingStrategy>,
    vector_sampling_strategy: Option<SamplingStrategy>,
    search_tracing_sampler_rate: Option<Fraction>,
    vector_tracing_sampler_rate: Option<Fraction>,
    otlp: Option<Otlp>,
});

#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum SamplingStrategy {
    Head,
    Tail,
}

section!(#[serde(default)] #[derive(Default)] Durability { pub commit_interval_ms: Option<Positive> });

section!(
    /// The custom-environment `oidc` block, which only the enterprise edition accepts. It is
    /// read to tell a misspelled key from the edition error.
    Oidc {
    environment: OidcEnvironment,
    tls: X509,
    token_endpoint: String,
    client_id: NonEmpty,
    client_secret_file: FilePath,
    idp_ca_file: FilePath,
    scope: Option<NonEmpty>,
    audience: Option<NonEmpty>,
    resource: Option<NonEmpty>,
});

#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum OidcEnvironment {
    Custom,
}

/// A field of another edition: any value is an error.
#[derive(Debug, Clone, serde::Serialize)]
struct CommunityUnsupported;

impl<'de> Deserialize<'de> for CommunityUnsupported {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(D::Error::custom("is not supported in the COMMUNITY edition"))
    }
}

impl SyncSource {
    /// Where the index catalog lives: the router of a sharded cluster, so that the mongots of all
    /// shards read the same rows, or else the replica set.
    pub fn catalog(&self) -> &Connection {
        self.router.as_ref().unwrap_or(&self.replica_set)
    }

    fn connections(&self) -> impl Iterator<Item = &Connection> {
        std::iter::once(&self.replica_set).chain(&self.router)
    }

    fn scram_tls(&self) -> impl Iterator<Item = &ClientTls> {
        self.connections().filter_map(|c| c.scram_auth.as_ref()?.tls.as_ref())
    }
}

/// `hostAndPort` is one host or a list of hosts.
fn one_or_many<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(NonEmpty),
        Many(Vec<NonEmpty>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(host) => vec![host.0],
        OneOrMany::Many(hosts) => hosts.into_iter().map(|host| host.0).collect(),
    })
}

impl Config {
    /// Where the HTTP health probes listen.
    pub fn health_address(&self) -> &str {
        self.health_check.as_ref().and_then(|health| health.address.as_deref()).unwrap_or("localhost:8080")
    }

    /// The most clauses a query may have.
    pub fn max_clause_count(&self) -> usize {
        let lucene = self.advanced_configs.querying.as_ref().and_then(|querying| querying.lucene.as_ref());
        let limit = lucene.and_then(|lucene| usize::try_from(lucene.max_clause_limit.as_ref()?.0).ok());
        limit.unwrap_or(1024)
    }

    /// How long a cursor stays open without being used, and how often that is checked
    /// (`CursorConfig`).
    pub fn idle_cursors(&self) -> (Duration, Duration) {
        let Cursor { cursor_idle_time_ms, idle_cursor_handling_rate_ms } = &self.advanced_configs.cursor;
        let millis = |given: &Option<Positive>, default_hours: u64| {
            let given = given.as_ref().and_then(|millis| u64::try_from(millis.0).ok());
            given.map_or(Duration::from_secs(default_hours * 3600), Duration::from_millis)
        };
        (millis(cursor_idle_time_ms, 2), millis(idle_cursor_handling_rate_ms, 1))
    }

    /// Whether a rejected query may end its stream, so that envoy retries it on another node.
    pub fn retries_via_load_balancer(&self) -> bool {
        self.advanced_configs.search_query_admission_control.should_retry_via_load_balancer
    }

    /// How deep `embeddedDocuments` fields may nest in an index definition.
    pub fn max_embedded_layers(&self) -> u32 {
        let definition = &self.advanced_configs.indexing.definition;
        definition.max_embedded_documents_nesting_level.unwrap_or(crate::definition::DEFAULT_MAX_EMBEDDED_LAYERS)
    }

    /// Reads the YAML file the command line names, merges the command line values into it and
    /// parses the result. Unknown fields are returned: the reference only warns about them.
    pub fn load(cli: &cli::Cli) -> Result<(Self, Vec<ParseError>), Box<dyn std::error::Error>> {
        let mut document = match &cli.config {
            Some(path) => from_yaml(&std::fs::read_to_string(path)?)?,
            None => Document::new(),
        };
        cli::splice(&mut document, &cli.values)?;
        Ok(parse(&document)?)
    }
}

pub fn parse(document: &Document) -> Result<(Config, Vec<ParseError>), ParseError> {
    let section = |path: &[&str]| path.iter().try_fold(document, |parent, key| parent.get_document(key).ok());
    // The OTLP and OIDC blocks are security relevant, so there an unknown key is fatal.
    for parent in ["tracing", "logging"] {
        if let Some(otlp) = section(&[parent, "otlp"]) {
            bsonx::from_document::<Otlp>(&Context::root(), otlp)?;
        }
    }
    for connection in ["replicaSet", "router"] {
        let path = ["syncSource", connection, "oidc"];
        let context = path.iter().fold(Context::root(), |context, key| context.child(key));
        let oidc = section(&path).map(|oidc| bsonx::from_document_lenient::<Oidc>(&context, oidc));
        if let Some(Ok((_, unknown))) = oidc
            && let Some(first) = unknown.into_iter().next()
        {
            return Err(first);
        }
    }
    bsonx::from_document_lenient(&Context::root(), document)
}

/// `YamlCodec.fromYaml`: the root must be a mapping.
fn from_yaml(yaml: &str) -> Result<Document, Box<dyn std::error::Error>> {
    match serde_norway::from_str(yaml)? {
        Bson::Document(document) => Ok(document),
        Bson::String(text) => Err(format!("no document at root level: {text}").into()),
        other => Err(format!("no document at root level: {other}").into()),
    }
}

#[cfg(test)]
mod tests;
