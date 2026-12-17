//! `replaceDataDir` and the packing side of `runner fixture`.

use std::collections::BTreeMap;

use bson::{Document, doc};

use super::{Run, StepFailure};
use crate::fixture::{self, CATALOG_DB, Fixture};
use crate::namespace::Namespace;
use crate::replset::WriteOp;

impl Run<'_, '_> {
    /// Replaces mongot's data directory and catalog with a fixture's, and rolls the oplog over so
    /// the fixture's resume tokens are not on the replica set, as after a restore or a move
    /// (chapter 17). Otherwise a resumed change stream would replay this suite's earlier
    /// scenarios. A running mongot is stopped first and started again afterwards; a stopped one
    /// stays stopped.
    pub(super) async fn replace_data_dir(&mut self, name: &str) -> Result<(), StepFailure> {
        let path = fixture::archive_path(&self.env.fixtures_dir, name);
        let bytes = tokio::fs::read(&path).await.map_err(|e| {
            StepFailure::scenario(format!(
                "no fixture archive {}: {e}; make it with `runner fixture {name}`",
                path.display()
            ))
        })?;
        let fixture = Fixture::decode(&bytes)
            .map_err(|e| StepFailure::scenario(format!("{}: {e}", path.display())))?;
        let running = self.mongot()?.is_running().await.map_err(infra)?;
        if running {
            self.stop_mongot().await?;
        }
        self.mongot()?
            .restore_data(&fixture.data)
            .await
            .map_err(infra)?;
        self.restore_catalog(&fixture.catalog).await?;
        self.env.replset.truncate_oplog().await.map_err(infra)?;
        if running {
            self.start_mongot(&[]).await?;
        }
        Ok(())
    }

    /// Stops mongot and packs its data volume and catalog.
    pub(super) async fn export_fixture(&mut self) -> Result<Fixture, StepFailure> {
        self.stop_mongot().await?;
        let data = self.mongot()?.pack_data().await.map_err(infra)?;
        let mut catalog = BTreeMap::new();
        for collection in self.catalog_collections().await? {
            let ns = catalog_ns(&collection)?;
            let docs = self
                .env
                .replset
                .find(&ns, Document::new())
                .await
                .map_err(infra)?;
            catalog.insert(collection, docs);
        }
        Ok(Fixture { data, catalog })
    }

    async fn restore_catalog(
        &self,
        catalog: &BTreeMap<String, Vec<Document>>,
    ) -> Result<(), StepFailure> {
        let rs = &self.env.replset;
        rs.drop_database(CATALOG_DB).await.map_err(infra)?;
        for (collection, docs) in catalog {
            if docs.is_empty() {
                continue;
            }
            let ns = catalog_ns(collection)?;
            rs.write(&WriteOp::Insert {
                ns,
                docs: docs.clone(),
            })
            .await
            .map_err(infra)?;
        }
        Ok(())
    }

    async fn catalog_collections(&self) -> Result<Vec<String>, StepFailure> {
        let reply = self
            .env
            .replset
            .command(
                CATALOG_DB,
                doc! { "listCollections": 1, "nameOnly": true, "filter": { "type": "collection" } },
            )
            .await
            .map_err(infra)?;
        let batch = reply
            .get_document("cursor")
            .and_then(|c| c.get_array("firstBatch"))
            .map_err(|e| infra(format!("listCollections reply: {e}")))?;
        batch
            .iter()
            .map(|entry| {
                entry
                    .as_document()
                    .and_then(|d| d.get_str("name").ok())
                    .map(str::to_owned)
                    .ok_or_else(|| infra("listCollections entry without a name"))
            })
            .collect()
    }
}

fn catalog_ns(collection: &str) -> Result<Namespace, StepFailure> {
    Namespace::try_from(format!("{CATALOG_DB}.{collection}")).map_err(infra)
}

fn infra(error: impl std::fmt::Display) -> StepFailure {
    StepFailure::infrastructure(error.to_string())
}
