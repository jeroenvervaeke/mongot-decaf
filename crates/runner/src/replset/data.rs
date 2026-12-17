use bson::{Bson, Document, doc};
use futures::TryStreamExt;
use mongodb::options::{
    Acknowledgment, CollectionOptions, ReadConcern, UpdateModifications, WriteConcern,
};
use mongodb::{ClientSession, Collection};

use super::{CommandError, ReplicaSet};
use crate::namespace::Namespace;

/// One write of a data step or of a transaction.
#[derive(Debug, Clone)]
pub enum WriteOp {
    Insert {
        ns: Namespace,
        docs: Vec<Document>,
    },
    Update {
        ns: Namespace,
        filter: Document,
        update: UpdateSpec,
        multi: bool,
    },
    Replace {
        ns: Namespace,
        filter: Document,
        doc: Document,
    },
    Delete {
        ns: Namespace,
        filter: Document,
    },
}

/// The second argument of an update: operators or a pipeline.
#[derive(Debug, Clone)]
pub enum UpdateSpec {
    Document(Document),
    Pipeline(Vec<Document>),
}

impl ReplicaSet {
    /// Creates a collection, with a fixed UUID when one is given.
    pub async fn create_collection(
        &self,
        ns: &Namespace,
        uuid: Option<uuid::Uuid>,
        collation: Option<Document>,
    ) -> Result<(), CommandError> {
        let mut create = doc! {
            "create": ns.collection(),
            "idIndex": { "v": 2, "key": { "_id": 1 }, "name": "_id_" },
        };
        if let Some(collation) = collation {
            if let Ok(id_index) = create.get_document_mut("idIndex") {
                id_index.insert("collation", collation.clone());
            }
            create.insert("collation", collation);
        }
        match uuid {
            Some(uuid) => {
                let entry = doc! {
                    "op": "c",
                    "ns": format!("{}.$cmd", ns.db()),
                    "ui": bson::Binary::from_uuid(bson::Uuid::from_bytes(uuid.into_bytes())),
                    "o": create,
                };
                self.command(
                    ns.db(),
                    doc! { "applyOps": [entry], "writeConcern": majority_doc() },
                )
                .await
                .map(drop)
            }
            None => {
                create.insert("writeConcern", majority_doc());
                self.command(ns.db(), create).await.map(drop)
            }
        }
    }

    /// Creates a view.
    pub async fn create_view(
        &self,
        ns: &Namespace,
        view_on: &str,
        pipeline: Bson,
    ) -> Result<(), CommandError> {
        self.command(
            ns.db(),
            doc! { "create": ns.collection(), "viewOn": view_on, "pipeline": pipeline, "writeConcern": majority_doc() },
        )
        .await
        .map(drop)
    }

    /// Applies one write with `w: majority`.
    pub async fn write(&self, op: &WriteOp) -> Result<(), CommandError> {
        let client = self.primary_client().await?;
        apply(&client, op, None).await
    }

    /// Applies several writes in one transaction, so they share one optime.
    pub async fn transaction(&self, ops: &[WriteOp]) -> Result<(), CommandError> {
        let client = self.primary_client().await?;
        let mut session = client.start_session().await.map_err(CommandError::Driver)?;
        session
            .start_transaction()
            .write_concern(majority())
            .await
            .map_err(CommandError::Driver)?;
        for op in ops {
            apply(&client, op, Some(&mut session)).await?;
        }
        session
            .commit_transaction()
            .await
            .map_err(CommandError::Driver)
    }

    /// Reads documents on the primary with read concern majority, sorted by `_id`.
    pub async fn find(
        &self,
        ns: &Namespace,
        filter: Document,
    ) -> Result<Vec<Document>, CommandError> {
        let client = self.primary_client().await?;
        let collection: Collection<Document> = client.database(ns.db()).collection(ns.collection());
        collection
            .find(filter)
            .sort(doc! { "_id": 1 })
            .read_concern(ReadConcern::majority())
            .await
            .map_err(CommandError::Driver)?
            .try_collect()
            .await
            .map_err(CommandError::Driver)
    }

    pub async fn drop_collection(&self, ns: &Namespace) -> Result<(), CommandError> {
        self.command(
            ns.db(),
            doc! { "drop": ns.collection(), "writeConcern": majority_doc() },
        )
        .await
        .map(drop)
    }

    pub async fn rename_collection(
        &self,
        from: &Namespace,
        to: &Namespace,
        drop_target: bool,
    ) -> Result<(), CommandError> {
        self.admin_command(doc! {
            "renameCollection": from.to_string(),
            "to": to.to_string(),
            "dropTarget": drop_target,
            "writeConcern": majority_doc(),
        })
        .await
        .map(drop)
    }

    pub async fn drop_database(&self, db: &str) -> Result<(), CommandError> {
        self.command(
            db,
            doc! { "dropDatabase": 1, "writeConcern": majority_doc() },
        )
        .await
        .map(drop)
    }
}

async fn apply(
    client: &mongodb::Client,
    op: &WriteOp,
    session: Option<&mut ClientSession>,
) -> Result<(), CommandError> {
    // Inside a transaction the commit carries the write concern; outside, every write has its own.
    let options = match session {
        Some(_) => CollectionOptions::default(),
        None => CollectionOptions::builder()
            .write_concern(majority())
            .build(),
    };
    let collection = |ns: &Namespace| -> Collection<Document> {
        client
            .database(ns.db())
            .collection_with_options(ns.collection(), options.clone())
    };
    match (op, session) {
        (WriteOp::Insert { ns, docs }, Some(s)) => {
            collection(ns).insert_many(docs).session(s).await.map(drop)
        }
        (WriteOp::Insert { ns, docs }, None) => collection(ns).insert_many(docs).await.map(drop),
        (
            WriteOp::Update {
                ns,
                filter,
                update,
                multi,
            },
            session,
        ) => {
            let c = collection(ns);
            let action = if *multi {
                c.update_many(filter.clone(), modifications(update))
            } else {
                c.update_one(filter.clone(), modifications(update))
            };
            match session {
                Some(s) => action.session(s).await.map(drop),
                None => action.await.map(drop),
            }
        }
        (WriteOp::Replace { ns, filter, doc }, Some(s)) => collection(ns)
            .replace_one(filter.clone(), doc)
            .session(s)
            .await
            .map(drop),
        (WriteOp::Replace { ns, filter, doc }, None) => collection(ns)
            .replace_one(filter.clone(), doc)
            .await
            .map(drop),
        (WriteOp::Delete { ns, filter }, Some(s)) => collection(ns)
            .delete_many(filter.clone())
            .session(s)
            .await
            .map(drop),
        (WriteOp::Delete { ns, filter }, None) => {
            collection(ns).delete_many(filter.clone()).await.map(drop)
        }
    }
    .map_err(CommandError::Driver)
}

/// An update document or an update pipeline.
fn modifications(update: &UpdateSpec) -> UpdateModifications {
    match update {
        UpdateSpec::Document(d) => UpdateModifications::Document(d.clone()),
        UpdateSpec::Pipeline(stages) => UpdateModifications::Pipeline(stages.clone()),
    }
}

fn majority() -> WriteConcern {
    WriteConcern::builder().w(Acknowledgment::Majority).build()
}

fn majority_doc() -> Document {
    doc! { "w": "majority" }
}
