use std::collections::BTreeMap;
use std::time::Duration;

use bson::{Bson, Document, doc};

use super::{Environment, Run, StepFailure};
use crate::config::{self, Placeholders};
use crate::mongot::{self, ConformanceFile, Mongot, MongotSpec};
use crate::proxy::PROXY_HOST;
use crate::render;
use crate::replset::{MONGOT_PASSWORD, WriteOp};
use crate::scenario::{IndexSetup, Namespace};

/// How long `start` waits for the gRPC port.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the `setup.indexes` shortcut waits for READY.
const INDEX_READY_TIMEOUT: Duration = Duration::from_secs(60);
const CONFIG_FILE: &str = "config.yml";
const PASSWORD_FILE: &str = "pwfile";
const OWNER_ONLY: u32 = 0o600;
const WORLD_READABLE: u32 = 0o644;

impl Run<'_, '_> {
    pub(super) async fn setup(&mut self) -> Result<(), StepFailure> {
        let setup = &self.scenario.setup;
        if !setup.mongot.feature_flags.is_empty() || !setup.mongot.dynamic_feature_flags.is_empty()
        {
            return Err(StepFailure::unsupported(
                "feature flag overrides need the patched image",
            ));
        }
        if setup.mongot.synonym_doc_limit.is_some() {
            return Err(StepFailure::unsupported(
                "synonymDocLimit cannot be set on any image",
            ));
        }
        if setup.mongod.tls.is_some() || !setup.mongod.users.is_empty() {
            return Err(StepFailure::unsupported("mongod TLS and extra users"));
        }
        self.env
            .embedding
            .reset(setup.embedding.as_ref().map(|e| crate::embedding::Model {
                dimensions: e.dimensions,
                vectors: e.vectors.clone(),
            }));
        self.create_data().await?;
        self.config = self.render_config(setup.mongot.config.clone())?;
        let placeholders = self.placeholders();
        self.flags = setup
            .mongot
            .flags
            .iter()
            .map(|f| placeholders.fill(f))
            .collect();
        self.create_mongot().await?;
        if !setup.mongot.no_start {
            self.start_mongot(&[]).await?;
        }
        for index in &setup.indexes {
            self.create_index(index).await?;
        }
        Ok(())
    }

    async fn create_data(&mut self) -> Result<(), StepFailure> {
        let setup = &self.scenario.setup.mongod;
        let rs = &self.env.replset;
        for collection in &setup.collections {
            let collation = collection
                .collation
                .as_ref()
                .map(|c| render::render_document(c, &self.captures))
                .transpose()
                .map_err(|e| StepFailure::scenario(e.to_string()))?;
            rs.create_collection(&collection.ns, collection.uuid, collation)
                .await
                .map_err(|e| {
                    StepFailure::infrastructure(format!("create {}: {e}", collection.ns))
                })?;
            let mut docs = collection
                .docs
                .iter()
                .map(|d| render::render_document(d, &self.captures))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| StepFailure::scenario(e.to_string()))?;
            if let Some(generate) = &collection.generate {
                docs.extend(self.generated(&generate.doc, generate.count)?);
            }
            for batch in docs.chunks(1000) {
                rs.write(&WriteOp::Insert {
                    ns: collection.ns.clone(),
                    docs: batch.to_vec(),
                })
                .await
                .map_err(|e| {
                    StepFailure::infrastructure(format!("insert into {}: {e}", collection.ns))
                })?;
            }
        }
        for view in &setup.views {
            let pipeline = render::render(&view.pipeline, &self.captures)
                .map_err(|e| StepFailure::scenario(e.to_string()))?;
            rs.create_view(&view.ns, &view.view_on, pipeline)
                .await
                .map_err(|e| {
                    StepFailure::infrastructure(format!("create view {}: {e}", view.ns))
                })?;
        }
        Ok(())
    }

    /// `count` copies of a document with `_id` 1 to `count`.
    pub(super) fn generated(
        &self,
        doc: &crate::template::Template,
        count: u32,
    ) -> Result<Vec<Document>, StepFailure> {
        let template = render::render_document(doc, &self.captures)
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        (1..=count)
            .map(|i| {
                let id = i32::try_from(i)
                    .map_err(|e| StepFailure::scenario(format!("generate count: {e}")))?;
                let mut doc = doc! { "_id": id };
                doc.extend(template.clone());
                Ok(doc)
            })
            .collect()
    }

    /// `base-config.yaml` merged with a scenario's config, placeholders filled.
    pub(super) fn render_config(
        &self,
        overlay: Option<serde_norway::Value>,
    ) -> Result<serde_norway::Value, StepFailure> {
        let merged = config::deep_merge(
            self.env.base_config.clone(),
            overlay.unwrap_or_else(config::empty),
        );
        Ok(self.placeholders().fill_value(merged))
    }

    pub(super) fn placeholders(&self) -> Placeholders {
        self.env.placeholders()
    }

    async fn create_mongot(&mut self) -> Result<(), StepFailure> {
        let name = format!("{}-mongot-{}", self.env.prefix, self.env.scenarios_run);
        let mongot = Mongot::create(self.env.mongot_spec(name))
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        self.mongot = Some(mongot);
        self.write_conformance_files().await
    }

    /// Writes the rendered config, the password file and `setup.files`.
    pub(super) async fn write_conformance_files(&self) -> Result<(), StepFailure> {
        let yaml = config::to_yaml(&self.config)
            .map_err(|e| StepFailure::scenario(format!("config: {e}")))?;
        let mut files = vec![
            ConformanceFile {
                path: CONFIG_FILE.to_owned(),
                content: yaml.into_bytes(),
                mode: WORLD_READABLE,
            },
            Environment::password_file(),
        ];
        let placeholders = self.placeholders();
        for file in &self.scenario.setup.files {
            let path = placeholders.fill(&file.path);
            let relative = path
                .strip_prefix(&format!("{}/", mongot::CONFORMANCE_DIR))
                .ok_or_else(|| {
                    StepFailure::unsupported(format!("setup file outside /conformance: {path}"))
                })?;
            let mode = match &file.mode {
                Some(m) => u32::from_str_radix(m, 8)
                    .map_err(|e| StepFailure::scenario(format!("mode {m}: {e}")))?,
                None => WORLD_READABLE,
            };
            files.push(ConformanceFile {
                path: relative.to_owned(),
                content: placeholders.fill(&file.content).into_bytes(),
                mode,
            });
        }
        self.mongot()?
            .write_conformance_files(&files)
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))
    }

    /// Starts mongot with the current config and flags, plus `extra` arguments, and waits until
    /// its gRPC port completes an HTTP/2 handshake.
    pub(super) async fn start_mongot(&mut self, extra: &[String]) -> Result<(), StepFailure> {
        let mut args = vec![
            "--config".to_owned(),
            format!("{}/{CONFIG_FILE}", mongot::CONFORMANCE_DIR),
        ];
        args.extend(self.flags.iter().cloned());
        args.extend(extra.iter().cloned());
        self.start_with_args(args).await
    }

    pub(super) async fn start_with_args(&mut self, args: Vec<String>) -> Result<(), StepFailure> {
        self.streams.clear();
        let mongot = self.mongot_mut()?;
        mongot.set_args(args);
        let ports = mongot
            .start()
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        let address = format!("127.0.0.1:{}", ports.grpc);
        self.grpc = Some(crate::grpc::GrpcClient::new(
            address.clone(),
            Duration::from_secs(120),
        ));
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            if handshake(&address).await {
                return Ok(());
            }
            if !self
                .mongot()?
                .is_running()
                .await
                .map_err(|e| StepFailure::infrastructure(e.to_string()))?
            {
                return Err(StepFailure::infrastructure("mongot exited during start"));
            }
            if tokio::time::Instant::now() > deadline {
                return Err(StepFailure::timeout(
                    "mongot's gRPC port did not accept connections within 60 s",
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn create_index(&mut self, index: &IndexSetup) -> Result<(), StepFailure> {
        let (target, view) = match &index.view {
            None => (index.ns.clone(), None),
            Some(view) => {
                let view = render::render_document(view, &self.captures)
                    .map_err(|e| StepFailure::scenario(e.to_string()))?;
                let source = self.view_source(&index.ns)?;
                (source, Some(view))
            }
        };
        let uuid = self.collection_uuid(&target).await?;
        let definition = render::render(&index.definition, &self.captures)
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        let mut user_command = doc! {
            "createSearchIndexes": target.collection(),
            "indexes": [{ "name": &index.name, "type": index.kind.as_str(), "definition": definition }],
        };
        if let Some(view) = &view {
            user_command.insert("view", view.clone());
        }
        let mut command = doc! {
            "manageSearchIndex": target.collection(),
            "$db": target.db(),
            "collectionUUID": uuid.clone(),
            "userCommand": user_command,
        };
        if let Some(view) = view {
            command.insert("view", view);
        }
        let reply = self.manage(command).await?;
        if reply.get("ok") != Some(&Bson::Int32(1)) && reply.get("ok") != Some(&Bson::Double(1.0)) {
            return Err(StepFailure::infrastructure(format!(
                "setup index {}: {reply}",
                index.name
            )));
        }
        self.wait_index_status(&target, &uuid, &index.name, "READY", INDEX_READY_TIMEOUT)
            .await
    }

    /// The source collection of a view created in setup.
    fn view_source(&self, ns: &Namespace) -> Result<Namespace, StepFailure> {
        let view = self
            .scenario
            .setup
            .mongod
            .views
            .iter()
            .find(|v| &v.ns == ns)
            .ok_or_else(|| {
                StepFailure::scenario(format!("index on {ns}, which is not a view in setup"))
            })?;
        Namespace::try_from(format!("{}.{}", ns.db(), view.view_on))
            .map_err(|e| StepFailure::scenario(e.to_string()))
    }

    /// The UUID of a collection as BSON binary subtype 4.
    pub(super) async fn collection_uuid(&self, ns: &Namespace) -> Result<Bson, StepFailure> {
        let reply = self
            .env
            .replset
            .command(
                ns.db(),
                doc! { "listCollections": 1, "filter": { "name": ns.collection() } },
            )
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_array("firstBatch").ok())
            .and_then(|b| b.first())
            .and_then(Bson::as_document)
            .and_then(|c| c.get_document("info").ok())
            .and_then(|i| i.get("uuid"))
            .cloned()
            .ok_or_else(|| StepFailure::scenario(format!("collection {ns} does not exist")))
    }

    pub(super) fn mongot(&self) -> Result<&Mongot, StepFailure> {
        self.mongot
            .as_ref()
            .ok_or_else(|| StepFailure::infrastructure("mongot was not created"))
    }

    pub(super) fn mongot_mut(&mut self) -> Result<&mut Mongot, StepFailure> {
        self.mongot
            .as_mut()
            .ok_or_else(|| StepFailure::infrastructure("mongot was not created"))
    }
}

/// Whether a gRPC server answers on the address. A published docker port accepts TCP before
/// mongot listens, so the probe is a health call for the server as a whole, which mongot
/// answers with a serving status as soon as its gRPC server runs.
async fn handshake(address: &str) -> bool {
    let mut client = crate::grpc::GrpcClient::new(address.to_owned(), Duration::from_secs(2));
    matches!(client.health(&[], "").await, Ok(Ok(_)))
}

/// The reply document of a manage call, or the failure it reported.
pub(super) fn reply_document(bytes: &[u8]) -> Result<Document, StepFailure> {
    Document::from_reader(bytes)
        .map_err(|e| StepFailure::infrastructure(format!("reply is not BSON: {e}")))
}

impl Environment {
    /// The values of `base-config.yaml` placeholders in this environment.
    pub(super) fn placeholders(&self) -> Placeholders {
        let conformance = mongot::CONFORMANCE_DIR;
        Placeholders {
            seed_list: self.proxy.seed_list(),
            values: BTreeMap::from([
                ("<dataDir>", mongot::DATA_DIR.to_owned()),
                ("<secretsDir>", format!("{conformance}/secrets")),
                ("<passwordFile>", format!("{conformance}/{PASSWORD_FILE}")),
                ("<configFile>", format!("{conformance}/{CONFIG_FILE}")),
                ("<fixtures>", format!("{conformance}/fixtures")),
                ("<grpcPort>", mongot::GRPC_PORT.to_string()),
                ("<healthPort>", mongot::HEALTH_PORT.to_string()),
                ("<metricsPort>", mongot::METRICS_PORT.to_string()),
                ("<embeddingUrl>", self.embedding.url()),
            ]),
        }
    }

    /// A mongot container on this environment's network that reaches the proxy and the provider.
    pub(super) fn mongot_spec(&self, name: String) -> MongotSpec {
        MongotSpec {
            image: self.mongot_image.clone(),
            helper_image: self.helper_image.clone(),
            name,
            network: self.replset.network().to_owned(),
            hosts: vec![
                (PROXY_HOST.to_owned(), self.gateway.clone()),
                (
                    crate::embedding::EMBEDDING_HOST.to_owned(),
                    self.gateway.clone(),
                ),
            ],
            args: Vec::new(),
        }
    }

    /// The password file of the `mongotUser`, for the `/conformance` volume.
    pub(super) fn password_file() -> ConformanceFile {
        ConformanceFile {
            path: PASSWORD_FILE.to_owned(),
            content: MONGOT_PASSWORD.as_bytes().to_vec(),
            mode: OWNER_ONLY,
        }
    }
}
