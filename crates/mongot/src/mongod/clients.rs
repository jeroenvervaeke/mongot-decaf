//! The clients that follow the reference's `MongoDbMetadataClient` and `AutoEmbeddingMongoClient`.

use std::time::Duration;

use bson::{Document, doc};
use futures::TryStreamExt;
use mongodb::Client;
use mongodb::action::Action;
use mongodb::options::{ClientOptions, ReadPreference, ServerAddress};
use mongodb::results::CollectionSpecification;

use super::{DEFAULT_CONNECTIONS, client, direct_client};

/// The clients of `MongoDbMetadataClient` for the member that replication reads from, made
/// again when another member takes over.
#[derive(Clone)]
pub struct MetadataClients {
    /// "database metadata resolver": collection infos, from the router when there is one.
    pub collections: Client,
    /// "server info resolver": the server's version.
    pub server_info: Client,
}

impl crate::replication::Clients for MetadataClients {}

impl MetadataClients {
    /// The clients for `member`, with the collection infos from `router` if there is one.
    pub fn new(options: &ClientOptions, member: ServerAddress, router: Option<(ClientOptions, ServerAddress)>) -> Option<Self> {
        let (collections_options, collections_member) = router.unwrap_or_else(|| (options.clone(), member.clone()));
        let collections = direct_client(collections_options, collections_member, "database metadata resolver", DEFAULT_CONNECTIONS).ok()?;
        let server_info = direct_client(options.clone(), member, "server info resolver", DEFAULT_CONNECTIONS).ok()?;
        Some(Self { collections, server_info })
    }
}

/// The collections and views of a database, from the member that the client's read preference
/// allows, as the reference lists them.
pub async fn collections(client: &Client, database: &str) -> Result<Vec<CollectionSpecification>, mongodb::error::Error> {
    let database = client.database(database);
    let command = database.run_cursor_command(doc! {"listCollections": 1, "cursor": {}});
    let listed: Vec<Document> =
        command.optional(client.selection_criteria().cloned(), |c, s| c.selection_criteria(s)).await?.try_collect().await?;
    listed.into_iter().map(|info| Ok(bson::deserialize_from_document(info)?)).collect()
}

/// The clients of `AutoEmbeddingMongoClient`, over the whole replica set.
pub struct AutoEmbeddingClients {
    pub writer: Client,
    /// Reads from a secondary when there is one, as the reference's URI asks.
    pub resolver: Client,
    pub leases: Client,
    /// The reference makes this client and never sends anything with it.
    _probe: Client,
}

impl AutoEmbeddingClients {
    pub fn new(options: &ClientOptions, writer_connections: usize) -> Result<Self, mongodb::error::Error> {
        let mut resolver = options.clone();
        resolver.selection_criteria = Some(ReadPreference::SecondaryPreferred { options: None }.into());
        let mut probe = options.clone();
        probe.server_selection_timeout = Some(Duration::from_secs(3));
        Ok(Self {
            writer: client(options.clone(), "AutoEmbedding Materialized View Writer", writer_connections)?,
            resolver: client(resolver, "AutoEmbedding Materialized View Collection Resolver", 1)?,
            leases: client(options.clone(), "Dynamic Lease Manager mongo client", 2)?,
            _probe: client(probe, "AutoEmbedding mongod-disk probe", 1)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use super::*;
    use crate::fake_mongod::{self, cursor};

    /// The only collection of every member is named after its port.
    struct NamedAfterPort;

    impl fake_mongod::Answer for NamedAfterPort {
        async fn answer(&self, _: Document, address: SocketAddr) -> Document {
            cursor(0, vec![doc! {"name": address.port().to_string(), "type": "collection", "options": {}, "info": {"readOnly": false}}])
        }
    }

    async fn member() -> SocketAddr {
        fake_mongod::replica_set(1, Arc::new(NamedAfterPort)).await[0]
    }

    fn address(address: SocketAddr) -> ServerAddress {
        ServerAddress::parse(address.to_string()).unwrap()
    }

    async fn listed_by(client: &Client) -> String {
        let listed = collections(client, "db").await.unwrap();
        listed.into_iter().map(|collection| collection.name).collect()
    }

    #[tokio::test]
    async fn the_collection_infos_come_from_the_router_when_there_is_one() {
        let (member, router) = (member().await, member().await);
        let options = ClientOptions::default();
        let clients = MetadataClients::new(&options, address(member), Some((options.clone(), address(router)))).unwrap();
        assert_eq!(listed_by(&clients.collections).await, router.port().to_string());
        assert_eq!(listed_by(&clients.server_info).await, member.port().to_string());
    }

    #[tokio::test]
    async fn the_collection_infos_come_from_the_member_without_a_router() {
        let member = member().await;
        let clients = MetadataClients::new(&ClientOptions::default(), address(member), None).unwrap();
        assert_eq!(listed_by(&clients.collections).await, member.port().to_string());
    }

    #[tokio::test]
    async fn the_view_resolver_lists_collections_on_a_secondary() {
        let set = fake_mongod::replica_set(2, Arc::new(NamedAfterPort)).await;
        let options = ClientOptions::builder().hosts(vec![address(set[0])]).build();
        let clients = AutoEmbeddingClients::new(&options, 1).unwrap();
        // The secondary is chosen once the driver has found it.
        let secondary = set[1].port().to_string();
        let on_secondary = async {
            while listed_by(&clients.resolver).await != secondary {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        assert!(tokio::time::timeout(std::time::Duration::from_secs(5), on_secondary).await.is_ok());
        assert_eq!(listed_by(&clients.writer).await, set[0].port().to_string());
    }
}
