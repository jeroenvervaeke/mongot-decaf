//! A stand-in for mongod in tests. It speaks the wire protocol and answers every command with
//! what its `Answer` returns.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use bson::{Document, Timestamp, doc};
use mongodb::options::{ClientOptions, ServerAddress};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The time of every reply.
pub const NOW: Timestamp = Timestamp { time: 100, increment: 1 };

/// What a stand-in answers to one command.
pub trait Answer: Send + Sync + 'static {
    fn answer(&self, command: Document, address: SocketAddr) -> impl Future<Output = Document> + Send;
}

/// Serves `answer` on a free port of this host.
pub async fn start<A: Answer>(answer: Arc<A>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            tokio::spawn(serve(answer.clone(), connection, address));
        }
    });
    address
}

/// A client of the stand-in at `address` with `connections`.
pub fn client(address: SocketAddr, connections: usize) -> mongodb::Client {
    let address = ServerAddress::parse(address.to_string()).unwrap();
    crate::mongod::direct_client(ClientOptions::default(), address, "test", connections).unwrap()
}

/// The answer to `hello`: the primary of a replica set of one.
pub fn hello(address: SocketAddr) -> Document {
    doc! {
        "isWritablePrimary": true, "ismaster": true, "helloOk": true, "setName": "rs", "hosts": [address.to_string()], "me": address.to_string(),
        "minWireVersion": 0, "maxWireVersion": 25, "maxBsonObjectSize": 16 << 20, "maxMessageSizeBytes": 48_000_000, "maxWriteBatchSize": 100_000,
        "logicalSessionTimeoutMinutes": 30,
    }
}

/// Starts a replica set of `members` stand-ins, the first of which is the primary. Each answers
/// `hello` as a member of it and every other command with `answer`.
pub async fn replica_set<A: Answer>(members: usize, answer: Arc<A>) -> Vec<SocketAddr> {
    let set = Arc::new(Mutex::new(Vec::new()));
    for _ in 0..members {
        let address = start(Arc::new(Member { set: set.clone(), answer: answer.clone() })).await;
        set.lock().unwrap().push(address);
    }
    set.lock().unwrap().clone()
}

/// A cursor with `documents` and a resume token.
pub fn cursor(id: i64, documents: Vec<Document>) -> Document {
    doc! {"cursor": {"id": id, "ns": "test.c", "firstBatch": documents, "postBatchResumeToken": {"_data": "820000006400000001"}}}
}

struct Member<A> {
    set: Arc<Mutex<Vec<SocketAddr>>>,
    answer: Arc<A>,
}

impl<A: Answer> Answer for Member<A> {
    async fn answer(&self, command: Document, address: SocketAddr) -> Document {
        if !matches!(command.keys().next().map(String::as_str), Some("hello" | "isMaster" | "ismaster")) {
            return self.answer.answer(command, address).await;
        }
        let set: Vec<String> = self.set.lock().unwrap().iter().map(SocketAddr::to_string).collect();
        let is_primary = set.first() == Some(&address.to_string());
        let mut reply = hello(address);
        reply.extend(doc! {"isWritablePrimary": is_primary, "ismaster": is_primary, "secondary": !is_primary, "hosts": set});
        reply
    }
}

async fn serve<A: Answer>(answer: Arc<A>, mut connection: TcpStream, address: SocketAddr) -> std::io::Result<()> {
    loop {
        // Length, request id, response to, opcode, flags and the kind of the section.
        let mut header = [0; 21];
        connection.read_exact(&mut header).await?;
        let mut body = vec![0; u32::from_le_bytes(header[..4].try_into().unwrap()) as usize - header.len()];
        connection.read_exact(&mut body).await?;
        let mut reply = answer.answer(bson::deserialize_from_slice(&body).unwrap(), address).await;
        reply.extend(doc! {"ok": 1.0, "operationTime": NOW, "$clusterTime": {"clusterTime": NOW, "signature": {}}});
        let reply = bson::serialize_to_vec(&reply).unwrap();
        let length = u32::try_from(reply.len() + header.len()).unwrap().to_le_bytes();
        let message = [&length, &[0; 4], &header[4..8], &2013_u32.to_le_bytes(), &[0; 5], reply.as_slice()].concat();
        connection.write_all(&message).await?;
    }
}
