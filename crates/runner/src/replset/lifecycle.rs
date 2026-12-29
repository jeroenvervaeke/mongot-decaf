use std::time::Duration;

use bson::doc;
use mongodb::Client;
use mongodb::options::ClientOptions;

use super::{
    COMMAND_TIMEOUT, KEY_FILE, MONGOD_PORT, MONGOT_PASSWORD, MONGOT_USER, Member, OPLOG_SIZE_MB,
    ROOT_PASSWORD, ROOT_USER, ReplicaSet, SET_NAME,
};
use crate::docker::{self, DockerError};

pub(crate) const MEMBERS: usize = 3;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

/// A replica set that could not be started.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("cannot connect to {member}: {source}")]
    Connect {
        member: String,
        source: mongodb::error::Error,
    },
    #[error("`{command}` failed in {member}: {output}")]
    Shell {
        member: String,
        command: String,
        output: String,
    },
    #[error("no primary within {0:?}")]
    NoPrimary(Duration),
    #[error(transparent)]
    Command(#[from] super::CommandError),
}

impl ReplicaSet {
    /// Starts three members from `image` on a new network named after `prefix`, initiates the
    /// set and creates the root and mongot users. Members have equal priority, so no election
    /// happens after a step-down except the one it causes.
    ///
    /// With `tls` the members accept TLS next to plain connections (`preferTLS`), so mongot can
    /// connect either way through the proxy, and they talk TLS to each other.
    pub async fn start(
        prefix: &str,
        image: &str,
        tls: Option<&MemberTls>,
    ) -> Result<Self, StartError> {
        let network = format!("{prefix}-net");
        let label = docker::owner_label();
        docker::run(&["network", "create", "--label", &label, &network]).await?;
        let mut members = Vec::with_capacity(MEMBERS);
        for i in 1..=MEMBERS {
            match start_member(prefix, image, &network, i, tls).await {
                Ok(member) => members.push(member),
                Err(e) => {
                    let names: Vec<String> = (1..=i).map(|n| format!("{prefix}-m{n}")).collect();
                    let names: Vec<&str> = names.iter().map(String::as_str).collect();
                    if let Err(cleanup) = docker::remove_containers(&names).await {
                        tracing::warn!(error = %cleanup, "cannot remove members after a failed start");
                    }
                    if let Err(cleanup) = docker::run(&["network", "rm", &network]).await {
                        tracing::warn!(error = %cleanup, "cannot remove the network after a failed start");
                    }
                    return Err(e);
                }
            }
        }
        let set = Self {
            prefix: prefix.to_owned(),
            image: image.to_owned(),
            network,
            members,
            changed_parameters: Vec::new(),
            query_settings_set: false,
        };
        if let Err(e) = set.initiate().await {
            if let Err(cleanup) = set.destroy().await {
                tracing::warn!(error = %cleanup, "cannot remove the replica set after a failed start");
            }
            return Err(e);
        }
        Ok(set)
    }

    /// Removes the containers and the network.
    pub async fn destroy(self) -> Result<(), DockerError> {
        let names: Vec<&str> = self.members.iter().map(|m| m.container.as_str()).collect();
        docker::remove_containers(&names).await?;
        docker::run_unchecked(&["network", "rm", &self.network], None, COMMAND_TIMEOUT).await?;
        Ok(())
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn image(&self) -> &str {
        &self.image
    }

    async fn initiate(&self) -> Result<(), StartError> {
        for member in &self.members {
            shell(&member.container, "db.adminCommand({ping: 1})").await?;
        }
        let config = doc! {
            "_id": SET_NAME,
            "members": (0_i32..).zip(&self.members).map(|(i, m)| doc! {
                "_id": i,
                "host": format!("{}:{MONGOD_PORT}", m.alias),
            }).collect::<Vec<_>>(),
        };
        let initiate = format!(
            "rs.initiate({})",
            bson::Bson::Document(config).into_relaxed_extjson()
        );
        let first = self
            .members
            .first()
            .ok_or(StartError::NoPrimary(STARTUP_TIMEOUT))?;
        shell(&first.container, &initiate).await?;
        self.create_root_user().await?;
        self.wait_for_primary(STARTUP_TIMEOUT).await?;
        self.ensure_mongot_user()
            .await
            .map_err(|e| StartError::Shell {
                member: first.container.clone(),
                command: "createUser mongotUser".to_owned(),
                output: e.to_string(),
            })?;
        Ok(())
    }

    /// Creates the root user on whichever member wins the first election, through the localhost
    /// exception.
    async fn create_root_user(&self) -> Result<(), StartError> {
        let script = format!(
            "if (db.hello().isWritablePrimary) {{ \
               db.getSiblingDB('admin').createUser({{user: '{ROOT_USER}', pwd: '{ROOT_PASSWORD}', roles: ['root']}}); \
               print('{CREATED}'); }}"
        );
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
        loop {
            for member in &self.members {
                if shell(&member.container, &script).await?.contains(CREATED) {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() > deadline {
                return Err(StartError::NoPrimary(STARTUP_TIMEOUT));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Creates `mongotUser` with the `searchCoordinator` role unless it exists.
    pub(super) async fn ensure_mongot_user(&self) -> Result<(), super::CommandError> {
        let admin = self.primary_client().await?.database("admin");
        let found = admin
            .run_command(doc! { "usersInfo": MONGOT_USER })
            .await
            .map_err(super::CommandError::Driver)?;
        let exists = found.get_array("users").is_ok_and(|u| !u.is_empty());
        if !exists {
            self.admin_command(doc! {
                "createUser": MONGOT_USER,
                "pwd": MONGOT_PASSWORD,
                "roles": ["searchCoordinator"],
                "writeConcern": { "w": "majority" },
            })
            .await?;
        }
        Ok(())
    }
}

/// Without it WiredTiger sizes its cache from the host's memory, not the container limit.
const CACHE_SIZE_GB: &str = "0.25";

/// The certificate and CA the members serve TLS with.
#[derive(Debug, Clone)]
pub struct MemberTls {
    /// Certificate and key, PEM.
    pub server_pem: String,
    pub ca_pem: String,
}

const TLS_ENV_PEM: &str = "MONGOD_TLS_PEM";
const TLS_ENV_CA: &str = "MONGOD_TLS_CA";

async fn start_member(
    prefix: &str,
    image: &str,
    network: &str,
    index: usize,
    tls: Option<&MemberTls>,
) -> Result<Member, StartError> {
    let container = format!("{prefix}-m{index}");
    let alias = format!("m{index}");
    let (write_certs, tls_options) = match tls {
        Some(_) => (
            format!(
                "printf %s \"${TLS_ENV_PEM}\" > /tmp/mongod.pem && printf %s \"${TLS_ENV_CA}\" > /tmp/ca.pem && "
            ),
            " --tlsMode preferTLS --tlsCertificateKeyFile /tmp/mongod.pem --tlsCAFile /tmp/ca.pem \
             --tlsAllowConnectionsWithoutCertificates",
        ),
        None => (String::new(), ""),
    };
    let script = format!(
        "{write_certs}rm -f /tmp/keyfile && printf %s {KEY_FILE} > /tmp/keyfile && chmod 400 /tmp/keyfile && exec mongod --replSet {SET_NAME} \
         --bind_ip_all --port {MONGOD_PORT} --keyFile /tmp/keyfile --oplogSize {OPLOG_SIZE_MB} \
         --wiredTigerCacheSizeGB {CACHE_SIZE_GB}{tls_options}"
    );
    let env: Vec<String> = tls
        .map(|t| {
            vec![
                "-e".to_owned(),
                format!("{TLS_ENV_PEM}={}", t.server_pem),
                "-e".to_owned(),
                format!("{TLS_ENV_CA}={}", t.ca_pem),
            ]
        })
        .unwrap_or_default();
    let publish = format!("127.0.0.1::{MONGOD_PORT}");
    let label = docker::owner_label();
    let memory = crate::memory::docker_limit(crate::memory::MONGOD_MIB);
    let mut args = vec![
        "run",
        "-d",
        "--label",
        &label,
        "--name",
        &container,
        "--network",
        network,
        "--network-alias",
        &alias,
        "--memory",
        &memory,
        // mongod keeps the files of dropped collections open for minutes, about 8 per scenario,
        // so a run of fast scenarios exceeds docker's default soft limit of 1024.
        "--ulimit",
        "nofile=64000:64000",
        "-p",
        &publish,
    ];
    args.extend(env.iter().map(String::as_str));
    args.extend(["--entrypoint", "bash", image, "-c", &script]);
    docker::run(&args).await?;
    let host_port = docker::host_port(&container, MONGOD_PORT).await?;
    let client = direct_client(host_port)
        .await
        .map_err(|source| StartError::Connect {
            member: container.clone(),
            source,
        })?;
    Ok(Member {
        container,
        alias,
        host_port,
        client,
        running: true,
    })
}

/// A client that talks to one member only, as root.
pub(super) async fn direct_client(host_port: u16) -> Result<Client, mongodb::error::Error> {
    let uri = format!(
        "mongodb://{ROOT_USER}:{ROOT_PASSWORD}@127.0.0.1:{host_port}/?directConnection=true&authSource=admin"
    );
    let mut options = ClientOptions::parse(&uri).await?;
    options.server_selection_timeout = Some(Duration::from_secs(10));
    options.connect_timeout = Some(Duration::from_secs(10));
    options.app_name = Some("conformance-runner".to_owned());
    Client::with_options(options)
}

/// Runs a mongosh script in a member, using the localhost exception before users exist. Retries
/// while mongod is not accepting connections yet.
/// What the root user script prints on the member that created the user.
const CREATED: &str = "root user created";

async fn shell(container: &str, script: &str) -> Result<String, StartError> {
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        let output = docker::run_unchecked(
            &["exec", container, "mongosh", "--quiet", "--eval", script],
            None,
            STARTUP_TIMEOUT,
        )
        .await?;
        if output.status == Some(0) {
            return Ok(output.stdout);
        }
        let not_up =
            output.stderr.contains("ECONNREFUSED") || output.stdout.contains("ECONNREFUSED");
        if !not_up || tokio::time::Instant::now() > deadline {
            return Err(StartError::Shell {
                member: container.to_owned(),
                command: script.to_owned(),
                output: format!("{}{}", output.stdout, output.stderr),
            });
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
