use std::time::Duration;

use bson::{Bson, Document, doc};

use super::{Environment, Run, StepFailure};
use crate::config::{self, Placeholders};
use crate::mongot::{self, ConformanceFile, Ending, Mongot, MongotSpec};
use crate::proxy::PROXY_HOST;
use crate::render;
use crate::replset::{MONGOT_PASSWORD, WriteOp};
use crate::scenario::{IndexSetup, Namespace};

/// How long `start` waits for the gRPC port.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the `setup.indexes` shortcut waits for READY. An auto-embedding index can lose a race
/// on its own lease version (`StaticLeaderLeaseManager.java`, "Fenced by a newer leader"), resync,
/// and reach READY only after two more 30 s status refreshes.
const INDEX_READY_TIMEOUT: Duration = Duration::from_secs(120);
const CONFIG_FILE: &str = "config.yml";
const PASSWORD_FILE: &str = "pwfile";
/// How many views may stack on each other before the lookup gives up.
const MAX_VIEW_DEPTH: usize = 20;

/// Where `manageSearchIndex` commands for an index go.
#[derive(Debug, Clone)]
pub(super) struct IndexTarget {
    /// The collection, or the collection a view reads from.
    pub collection: Namespace,
    /// That collection's UUID, as BSON binary subtype 4.
    pub uuid: Bson,
    /// The view's name when the index is on a view.
    pub view: Option<String>,
    /// The pipelines of the views between `ns` and the collection, source view first, as
    /// mongod sends them in `view.effectivePipeline`.
    pub effective_pipeline: Vec<Bson>,
}
const OWNER_ONLY: u32 = 0o600;
pub(super) const WORLD_READABLE: u32 = 0o644;

/// What a start waits for before the next step runs.
#[derive(Debug, Clone, Copy)]
pub(super) enum Readiness {
    /// The container runs.
    Running,
    /// The gRPC port completes an HTTP/2 handshake.
    GrpcHandshake,
}

impl Run<'_, '_> {
    pub(super) async fn setup(&mut self) -> Result<(), StepFailure> {
        let setup = &self.scenario.setup;
        self.env
            .embedding
            .reset(setup.embedding.as_ref().map(|e| crate::embedding::Model {
                dimensions: e.dimensions,
                vectors: e.vectors.clone(),
            }));
        self.create_data().await?;
        self.create_users().await?;
        self.config = self.render_config(setup.mongot.config.clone())?;
        let placeholders = self.placeholders();
        self.flags = setup
            .mongot
            .flags
            .iter()
            .flat_map(|f| placeholders.fill_arg(f))
            .chain(self.overrides_flags())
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

    /// The content of a fixture file, named by its path in the mongot container, such as
    /// `<fixtures>/certs/ca.pem`. The runner reads its own copy.
    pub(super) fn fixture(&self, raw: &str) -> Result<Vec<u8>, StepFailure> {
        let path = self.placeholders().fill(raw);
        let relative = path
            .strip_prefix(mongot::CONFORMANCE_DIR)
            .and_then(|p| p.strip_prefix('/'))
            .unwrap_or(&path);
        self.env
            .fixtures
            .iter()
            .find(|f| f.path == relative)
            .map(|f| f.content.clone())
            .ok_or_else(|| StepFailure::scenario(format!("no fixture {path}")))
    }

    /// The environment's placeholders plus those of the setup's users.
    pub(super) fn placeholders(&self) -> Placeholders {
        let mut placeholders = self.env.placeholders();
        placeholders.values.extend(self.user_placeholders());
        placeholders
    }

    async fn create_mongot(&mut self) -> Result<(), StepFailure> {
        let name = format!("{}-mongot-{}", self.env.prefix, self.env.scenarios_run);
        let mongot = Mongot::create(self.env.mongot_spec(name, self.image()?))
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
        files.extend(self.overrides_file()?);
        files.extend(self.user_password_files());
        files.extend(self.env.fixtures.iter().cloned());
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
        let args = self.mongot_args(extra);
        self.start_with_args(args, Readiness::GrpcHandshake).await
    }

    /// The arguments for a start with the current config and flags, plus `extra`.
    pub(super) fn mongot_args(&self, extra: &[String]) -> Vec<String> {
        let mut args = vec![
            "--config".to_owned(),
            format!("{}/{CONFIG_FILE}", mongot::CONFORMANCE_DIR),
        ];
        args.extend(self.flags.iter().cloned());
        args.extend(extra.iter().cloned());
        args
    }

    pub(super) async fn start_with_args(
        &mut self,
        args: Vec<String>,
        readiness: Readiness,
    ) -> Result<(), StepFailure> {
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
        match readiness {
            Readiness::Running => return Ok(()),
            Readiness::GrpcHandshake => {}
        }
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            let ready = if self.grpc_uses_tls() {
                self.tls_handshake(&address).await
            } else {
                handshake(&address).await
            };
            if ready {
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
        let view = index
            .view
            .as_ref()
            .map(|v| render::render_document(v, &self.captures))
            .transpose()
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        let target = self.index_target(&index.ns).await?;
        // Without an explicit `view`, send what mongod sends for an index on a view.
        let view = view.or_else(|| {
            target.view.as_ref().map(|name| {
                doc! { "name": name, "effectivePipeline": target.effective_pipeline.clone() }
            })
        });
        let collection = target.collection.clone();
        let definition = render::render(&index.definition, &self.captures)
            .map_err(|e| StepFailure::scenario(e.to_string()))?;
        let user_command = doc! {
            "createSearchIndexes": collection.collection(),
            "indexes": [{ "name": &index.name, "type": index.kind.as_str(), "definition": definition }],
        };
        let mut command = doc! {
            "manageSearchIndex": collection.collection(),
            "$db": collection.db(),
            "collectionUUID": target.uuid.clone(),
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
        self.wait_index_status(&target, &index.name, "READY", INDEX_READY_TIMEOUT)
            .await
    }

    /// Where `manageSearchIndex` sends commands for an index on `ns`: the collection itself, or
    /// for a view the collection the view reads from, with the view's name. A collection that no
    /// longer exists, such as one a step dropped, is addressed by the UUID setup gave it.
    pub(super) async fn index_target(&self, ns: &Namespace) -> Result<IndexTarget, StepFailure> {
        let mut current = ns.clone();
        let mut effective_pipeline: Vec<Bson> = Vec::new();
        for _ in 0..MAX_VIEW_DEPTH {
            let Some(info) = self.collection_info(&current).await? else {
                return self.declared_target(&current, ns);
            };
            match info.get_str("type") {
                Ok("view") => {
                    let options = info
                        .get_document("options")
                        .map_err(|e| StepFailure::infrastructure(format!("view {current}: {e}")))?;
                    let source = options
                        .get_str("viewOn")
                        .map_err(|e| StepFailure::infrastructure(format!("view {current}: {e}")))?;
                    let mut pipeline = options.get_array("pipeline").cloned().unwrap_or_default();
                    pipeline.append(&mut effective_pipeline);
                    effective_pipeline = pipeline;
                    current = Namespace::try_from(format!("{}.{source}", current.db()))
                        .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
                }
                Ok(_) | Err(_) => {
                    let uuid = info
                        .get_document("info")
                        .ok()
                        .and_then(|i| i.get("uuid"))
                        .cloned()
                        .ok_or_else(|| {
                            StepFailure::infrastructure(format!("{current} has no uuid: {info}"))
                        })?;
                    let view = (current != *ns).then(|| ns.collection().to_owned());
                    return Ok(IndexTarget {
                        collection: current,
                        uuid,
                        view,
                        effective_pipeline,
                    });
                }
            }
        }
        Err(StepFailure::scenario(format!(
            "{ns} is nested more than {MAX_VIEW_DEPTH} views deep"
        )))
    }

    /// The target of a collection that does not exist, from the UUID setup declared for it.
    fn declared_target(
        &self,
        collection: &Namespace,
        ns: &Namespace,
    ) -> Result<IndexTarget, StepFailure> {
        let uuid = self
            .scenario
            .setup
            .mongod
            .collections
            .iter()
            .find(|c| &c.ns == collection)
            .and_then(|c| c.uuid)
            .ok_or_else(|| {
                StepFailure::scenario(format!(
                    "collection {collection} does not exist and setup gives it no uuid"
                ))
            })?;
        Ok(IndexTarget {
            collection: collection.clone(),
            uuid: Bson::Binary(bson::Binary::from_uuid(bson::Uuid::from_bytes(
                uuid.into_bytes(),
            ))),
            view: (collection != ns).then(|| ns.collection().to_owned()),
            effective_pipeline: Vec::new(),
        })
    }

    /// The `listCollections` entry of a collection or view, if it exists.
    async fn collection_info(&self, ns: &Namespace) -> Result<Option<Document>, StepFailure> {
        let reply = self
            .env
            .replset
            .command(
                ns.db(),
                doc! { "listCollections": 1, "filter": { "name": ns.collection() } },
            )
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))?;
        Ok(reply
            .get_document("cursor")
            .ok()
            .and_then(|c| c.get_array("firstBatch").ok())
            .and_then(|b| b.first())
            .and_then(Bson::as_document)
            .cloned())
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
            values: [
                ("<dataDir>", mongot::DATA_DIR.to_owned()),
                ("<secretsDir>", format!("{conformance}/secrets")),
                ("<passwordFile>", format!("{conformance}/{PASSWORD_FILE}")),
                ("<mongotUserPassword>", MONGOT_PASSWORD.to_owned()),
                ("<configFile>", format!("{conformance}/{CONFIG_FILE}")),
                ("<fixtures>", format!("{conformance}/fixtures")),
                ("<grpcPort>", mongot::GRPC_PORT.to_string()),
                ("<healthPort>", mongot::HEALTH_PORT.to_string()),
                ("<metricsPort>", mongot::METRICS_PORT.to_string()),
                ("<embeddingUrl>", self.embedding.url()),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
        }
    }

    /// A mongot container on this environment's network that reaches the proxy and the provider.
    pub(super) fn mongot_spec(&self, name: String, image: &str) -> MongotSpec {
        MongotSpec {
            image: image.to_owned(),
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
            docker_args: self
                .coverage_volume
                .iter()
                .flat_map(|v| {
                    [
                        "--volume".to_owned(),
                        format!("{v}:{}", super::COVERAGE_DIR),
                    ]
                })
                .collect(),
            ending: if self.coverage_volume.is_some() {
                Ending::Stop
            } else {
                Ending::Kill
            },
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
