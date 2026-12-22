//! The connections to mongod: one driver client per purpose, as the reference has, the member
//! that initial syncs read from, the server's version and the topology probe.

mod clients;

pub use clients::{AutoEmbeddingClients, MetadataClients, collections};

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bson::{Document, doc};
use mongodb::error::{ErrorKind, WriteFailure};
use mongodb::event::EventHandler;
use mongodb::event::sdam::SdamEvent;
use mongodb::options::{
    AuthMechanism, ClientOptions, Credential, ReadConcern, ServerAddress, ServerMonitoringMode, TagSet, Tls, TlsOptions,
};
use mongodb::{Client, ServerType};

use crate::config::{Connection, FilePath, ReadPreference, ReplicationReader, Tag};
use crate::json::spaced;
use crate::tls::{TlsError, certificate_and_key};

/// `InitialSyncHostProvider`: how long startup waits for every seed to answer.
const DISCOVERY_WAIT: Duration = Duration::from_secs(10);
const SYNC_HOSTS: &str = "com.xgen.mongot.config.provider.community.InitialSyncHostProvider";

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("Secret file {0} does not exist")]
    NoSecret(String),
    #[error("Secret file {0} permissions are too permissive (must only be readable by owner)")]
    SecretTooPermissive(String),
    #[error("{0}")]
    Read(#[from] std::io::Error),
    #[error("{0}")]
    Driver(#[from] mongodb::error::Error),
    #[error("Failed to build SslContextFactory from cert/key file\nCaused by: {0}")]
    Tls(#[from] TlsError),
}

impl ConnectError {
    /// What the crash line says that failed.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NoSecret(_) | Self::SecretTooPermissive(_) | Self::Read(_) => "failed to read password file",
            Self::Driver(_) | Self::Tls(_) => "failed to bootstrap",
        }
    }
}

/// `SecretsParser.readSecretFile`: the trimmed content of a file only its owner can read.
pub fn read_secret(path: &str) -> Result<String, ConnectError> {
    let metadata = std::fs::metadata(Path::new(path)).map_err(|_e| ConnectError::NoSecret(path.to_owned()))?;
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(ConnectError::SecretTooPermissive(path.to_owned()));
    }
    Ok(std::fs::read_to_string(path)?.trim().to_owned())
}

/// A driver error in the words of the Java driver (`MongoCommandException`,
/// `MongoWriteException`), for users and log lines.
pub fn describe(error: &mongodb::error::Error) -> String {
    let address = error.server_address().map(ToString::to_string).unwrap_or_default();
    let json = |document: Document| spaced(&bson::Bson::from(document).into_relaxed_extjson());
    match error.kind.as_ref() {
        ErrorKind::Command(command) => {
            let failed = command_failed(command.code, &command.code_name, &command.message);
            match error.server_response().and_then(|response| Document::try_from(response.as_ref()).ok()) {
                Some(response) => format!("{failed} on server {address}. The full response is {}", json(response)),
                None => failed,
            }
        }
        ErrorKind::Write(WriteFailure::WriteError(write)) => {
            let (code, message, details) = (write.code, &write.message, json(write.details.clone().unwrap_or_default()));
            format!(
                "Write operation error on MongoDB server {address}. Write error: WriteError{{code={code}, message='{message}', details={details}}}."
            )
        }
        other => other.to_string(),
    }
}

/// The text for a command that a server refused. An error code may have no name.
pub fn command_failed(code: i32, name: &str, message: &str) -> String {
    let name = if name.is_empty() { String::new() } else { format!(" ({name})") };
    format!("Command execution failed on MongoDB server with error {code}{name}: '{message}'")
}

/// The driver options every client of one sync source starts from. Reads the password file.
pub async fn options(connection: &Connection) -> Result<ClientOptions, ConnectError> {
    let mut options = match &connection.srv_host {
        Some(host) => ClientOptions::parse(format!("mongodb+srv://{host}/")).await?,
        None => ClientOptions::builder().hosts(Vec::new()).build(),
    };
    for host in &connection.host_and_port {
        options.hosts.push(ServerAddress::parse(host)?);
    }
    let mut tls = TlsOptions::default();
    let mut credential = Credential::default();
    let enabled = match (&connection.scram_auth, &connection.x509) {
        (Some(scram), _) => {
            credential.username = Some(scram.username.0.clone());
            credential.password = Some(read_secret(&scram.password_file.0)?);
            credential.source = Some(scram.auth_source.as_ref().map_or("admin", |s| &s.0).to_owned());
            let scram_tls = scram.tls.clone().unwrap_or_default();
            tls.ca_file_path = scram_tls.ca_file.map(|file| file.0.into());
            tls.cert_key_pem = client_key(scram_tls.tls_certificate_key_file, scram_tls.tls_certificate_key_file_password_file)?;
            // An SRV connection string turns TLS on, unless the config says otherwise.
            scram_tls.enabled || (scram.tls.is_none() && connection.srv_host.is_some())
        }
        (None, x509) => {
            credential.mechanism = Some(AuthMechanism::MongoDbX509);
            let x509 = x509.clone().unwrap_or_default();
            tls.ca_file_path = x509.ca_file.map(|file| file.0.into());
            tls.cert_key_pem = client_key(x509.tls_certificate_key_file, x509.tls_certificate_key_file_password_file)?;
            true
        }
    };
    options.credential = Some(credential);
    options.tls = Some(if enabled { Tls::Enabled(tls) } else { Tls::Disabled });
    options.read_concern = Some(ReadConcern::majority());
    options.server_selection_timeout = Some(DISCOVERY_WAIT);
    Ok(options)
}

/// The certificate and the key that mongot presents to mongod.
fn client_key(file: Option<FilePath>, password_file: Option<FilePath>) -> Result<Option<String>, ConnectError> {
    let password_file = password_file.map(|file| file.0);
    Ok(file.map(|file| certificate_and_key(&file.0, password_file.as_deref())).transpose()?)
}

/// `MongoClientBuilder.Defaults.SINGLE_THREAD_MAX_CONNECTIONS`.
pub const DEFAULT_CONNECTIONS: usize = 20;

/// A client named `mongot <description>`, as the reference names its clients, with at most
/// `connections` requests at the same time.
pub fn client(mut options: ClientOptions, description: &str, connections: usize) -> Result<Client, mongodb::error::Error> {
    options.app_name = Some(format!("mongot {description}"));
    options.max_pool_size = Some(u32::try_from(connections).unwrap_or(u32::MAX));
    if options.sdam_event_handler.is_none() {
        let mechanism = mechanism_tag(&options);
        options.sdam_event_handler = Some(EventHandler::callback(move |event| count_handshake_failure(&event, mechanism)));
    }
    if options.cmap_event_handler.is_none() {
        let name = options.app_name.as_deref().unwrap_or_default();
        options.cmap_event_handler = Some(crate::metrics::server::connection_meters("", name));
    }
    Client::with_options(options)
}

/// A client that talks to one member only.
pub fn direct_client(
    mut options: ClientOptions,
    member: ServerAddress,
    description: &str,
    connections: usize,
) -> Result<Client, mongodb::error::Error> {
    (options.hosts, options.direct_connection) = (vec![member], Some(true));
    // Polling keeps the monitor on one connection, as the Java driver's is.
    options.server_monitoring_mode = Some(ServerMonitoringMode::Poll);
    client(options, description, connections)
}

/// A client of one member for replication, whose pools count in meters whose names start with
/// `prefix`.
pub fn replication_client(
    options: ClientOptions,
    member: ServerAddress,
    description: &str,
    connections: usize,
    prefix: &str,
) -> Result<Client, mongodb::error::Error> {
    direct_client(metered(options, description, prefix), member, description, connections)
}

/// The options of a replication client `description`, whose pools count in meters whose names
/// start with `prefix`.
pub fn metered(mut options: ClientOptions, description: &str, prefix: &str) -> ClientOptions {
    options.cmap_event_handler = Some(crate::metrics::server::connection_meters(prefix, &format!("mongot {description}")));
    options
}

/// `Errors.INVALID_AUTHENTICATION_ERROR_CODES`: UserNotFound, Unauthorized, AuthenticationFailed,
/// AuthSchemaIncompatible and AuthenticationRestrictionUnmet.
const INVALID_AUTHENTICATION_CODES: [i32; 5] = [11, 13, 18, 69, 214];

/// `InstrumentedServerListenerFactory.mechanismTag`: a credential without a mechanism is SCRAM.
fn mechanism_tag(options: &ClientOptions) -> &'static str {
    let mechanism = options.credential.as_ref().and_then(|credential| credential.mechanism.as_ref());
    if mechanism.is_some() { "x509" } else { "scram" }
}

/// `InstrumentedServerListener`: counts a member that became unusable because mongod refused
/// the credentials.
fn count_handshake_failure(event: &SdamEvent, mechanism: &str) {
    let SdamEvent::ServerDescriptionChanged(change) = event else { return };
    let Some(error) = change.new_description.error() else { return };
    // The driver keeps mongod's error code as the cause of some authentication errors only.
    let cause = std::error::Error::source(error).and_then(|cause| cause.downcast_ref::<mongodb::error::Error>());
    let refused = match (error.kind.as_ref(), cause.map(|cause| cause.kind.as_ref())) {
        (ErrorKind::Authentication { .. }, Some(ErrorKind::Command(command))) => INVALID_AUTHENTICATION_CODES.contains(&command.code),
        (ErrorKind::Authentication { .. }, _) => true,
        _ => false,
    };
    if refused {
        crate::metrics::count("mongoClient.auth.handshakeFailure", &[("mechanism", mechanism), ("stage", "handshake")]);
    }
}

/// What monitoring says about a member: its role and its tags.
type Member = (ServerType, TagSet);
type Members = HashMap<ServerAddress, Member>;

/// A client over the whole replica set that sees the members as its driver does, so that a
/// command can go where the read preference sends it (`ClusterBinding`) and its cursor can stay
/// on that member.
#[derive(Clone)]
pub struct Cluster {
    pub client: Client,
    members: Arc<Mutex<Members>>,
    reader: Option<ReplicationReader>,
}

impl Cluster {
    pub fn new(
        mut options: ClientOptions,
        reader: Option<ReplicationReader>,
        description: &str,
        connections: usize,
    ) -> Result<Self, mongodb::error::Error> {
        let members: Arc<Mutex<Members>> = Arc::default();
        let seen = members.clone();
        let mechanism = mechanism_tag(&options);
        options.sdam_event_handler = Some(EventHandler::callback(move |event| {
            count_handshake_failure(&event, mechanism);
            if let (SdamEvent::ServerDescriptionChanged(change), Ok(mut seen)) = (event, seen.lock()) {
                let member = &change.new_description;
                seen.insert(change.address.clone(), (member.server_type(), member.tags().cloned().unwrap_or_default()));
            }
        }));
        Ok(Self { client: client(options, description, connections)?, members, reader })
    }

    /// The members that the read preference allows now, best first.
    pub fn allowed(&self) -> Vec<ServerAddress> {
        allowed(&self.members(), self.reader.as_ref())
    }

    fn members(&self) -> Members {
        self.members.lock().map(|members| members.clone()).unwrap_or_default()
    }
}

/// The members of the replica set as a monitoring client sees them, and which of them
/// replication may read from (`InitialSyncHostProvider`).
pub struct SyncHosts(Cluster);

impl SyncHosts {
    /// Starts monitoring and waits until every seed has answered.
    pub async fn discover(mut options: ClientOptions, reader: Option<ReplicationReader>) -> Result<Self, mongodb::error::Error> {
        options.heartbeat_freq = Some(Duration::from_secs(5));
        let seeds = options.hosts.clone();
        let hosts = Self(Cluster::new(options, reader, "initial sync host provider", 1)?);
        let answered = || seeds.iter().all(|seed| hosts.0.members().get(seed).is_some_and(|(role, _)| *role != ServerType::Unknown));
        let deadline = Instant::now() + DISCOVERY_WAIT;
        while !answered() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if answered() {
            crate::info!(SYNC_HOSTS, "Topology discovery complete");
        } else {
            crate::warn!(SYNC_HOSTS, "Timed out waiting for full topology discovery; proceeding with partial view");
        }
        Ok(hosts)
    }

    /// Picks the member to read from, if one matches the read preference now.
    pub fn select(&self) -> Option<ServerAddress> {
        let host = self.0.allowed().into_iter().next();
        if let Some(host) = &host {
            crate::info!(SYNC_HOSTS, "Selected initial sync host", "hostAndPort" => host.to_string());
        }
        host
    }

    /// Whether replication may still read from `host`.
    pub fn allows(&self, host: &ServerAddress) -> bool {
        self.0.allowed().contains(host)
    }
}

/// The members that the configured read preference allows, best first (`ReadPreference.choose`).
fn allowed(members: &Members, reader: Option<&ReplicationReader>) -> Vec<ServerAddress> {
    let tag_sets = reader.map(|reader| reader.tag_sets.as_slice()).unwrap_or_default();
    let has_tags = |tags: &TagSet| {
        let has = |tag: &Tag| tags.get(&tag.name.0) == Some(&tag.value.0);
        tag_sets.is_empty() || tag_sets.iter().any(|set| set.iter().all(has))
    };
    let of = |role: ServerType, with_tags: bool| {
        let found = members.iter().filter(|(_, (own, tags))| *own == role && (!with_tags || has_tags(tags)));
        let mut found: Vec<ServerAddress> = found.map(|(address, _)| address.clone()).collect();
        found.sort_by_key(ToString::to_string);
        found
    };
    let (primary, secondaries) = (|| of(ServerType::RsPrimary, false), || of(ServerType::RsSecondary, true));
    let first_found = |first: Vec<ServerAddress>, other: Vec<ServerAddress>| if first.is_empty() { other } else { first };
    match reader.map_or(ReadPreference::SecondaryPreferred, |reader| reader.read_preference) {
        ReadPreference::Primary => primary(),
        ReadPreference::PrimaryPreferred => first_found(primary(), secondaries()),
        ReadPreference::Secondary => secondaries(),
        ReadPreference::SecondaryPreferred => first_found(secondaries(), primary()),
        ReadPreference::Nearest => [of(ServerType::RsPrimary, true), secondaries()].concat(),
    }
}

/// `MongoDbMetadataClient.refreshServerInfo`: reads the server version and the replica set id
/// from one member. A failure is logged and startup goes on. Returns the version.
pub async fn refresh_server_info(member: &Client) -> Option<[i32; 3]> {
    const LOGGER: &str = "com.xgen.mongot.util.mongodb.MongoDbDatabase";
    let admin = member.database("admin");
    let version = match admin.run_command(doc! {"buildInfo": true}).await {
        Ok(info) => {
            let parts = info.get_array("versionArray").into_iter().flatten().filter_map(bson::Bson::as_i32);
            <[i32; 3]>::try_from(parts.take(3).collect::<Vec<_>>()).ok()
        }
        Err(e) => {
            crate::warn!(LOGGER, "failed to retrieve buildInfo from server", "stack_trace" => crate::log::chain(&e));
            None
        }
    };
    if let Err(e) = admin.run_command(doc! {"replSetGetConfig": 1}).await {
        crate::warn!(LOGGER, "failed to retrieve rsId from server", "stack_trace" => crate::log::chain(&e));
    }
    let shown = version.map_or_else(
        || "unknown".to_owned(),
        |[major, minor, patch]| format!("MongoDbVersion[major={major}, minor={minor}, patch={patch}]"),
    );
    crate::metrics::gauge("mongodb.version", &[("version", &shown)]).set(1.0);
    version
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(0o600, true)]
    #[case(0o400, true)]
    #[case(0o644, false)]
    #[case(0o640, false)]
    fn a_secret_must_be_readable_by_its_owner_only(#[case] mode: u32, #[case] accepted: bool) {
        let path = std::env::temp_dir().join(format!("mongot-secret-{mode:o}-{}", std::process::id()));
        std::fs::write(&path, " secret\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(read_secret(path.to_str().unwrap()).ok(), accepted.then(|| "secret".to_owned()));
    }

    #[rstest]
    #[case(291, "NoQueryExecutionPlans", "Command execution failed on MongoDB server with error 291 (NoQueryExecutionPlans): 'no plan'")]
    #[case(5, "", "Command execution failed on MongoDB server with error 5: 'no plan'")]
    fn a_refused_command_is_worded_as_the_java_driver_words_it(#[case] code: i32, #[case] name: &str, #[case] text: &str) {
        assert_eq!(command_failed(code, name, "no plan"), text);
    }

    #[test]
    fn a_missing_secret_is_reported_by_name() {
        let error = read_secret("/no/such/secret").unwrap_err();
        assert_eq!(error.to_string(), "Secret file /no/such/secret does not exist");
    }
}
