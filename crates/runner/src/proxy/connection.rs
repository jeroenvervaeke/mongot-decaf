use std::sync::Arc;
use std::sync::atomic::Ordering;

use bson::{Bson, Document};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::rules::{FaultAction, Framing, Recorded, Transform};
use super::wire::{self, Frame};
use super::{State, lock};

/// Request ids of the replies the proxy writes itself, far from the driver's own ids.
const SYNTHETIC_REQUEST_ID: i32 = 0x5EED_0000;

pub(super) async fn accept_loop(listener: TcpListener, member: usize, state: Arc<State>) {
    loop {
        let Ok((client, _)) = listener.accept().await else {
            continue;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut epoch = state.epoch.subscribe();
            tokio::select! {
                result = accept(client, member, Arc::clone(&state)) => {
                    if let Err(e) = result {
                        tracing::debug!(member, error = %e, "proxy connection ended");
                    }
                }
                _ = epoch.changed() => {}
            }
        });
    }
}

/// A request waiting for its reply.
struct Pending {
    seq: u64,
    transform: Option<Transform>,
}

type PendingMap = Arc<std::sync::Mutex<std::collections::HashMap<i32, Pending>>>;

/// Connects to the member and serves the client, over TLS on both sides when the client opens
/// with a TLS handshake.
async fn accept(client: TcpStream, member: usize, state: Arc<State>) -> std::io::Result<()> {
    let upstream_address = lock(&state.upstreams)
        .get(member)
        .copied()
        .ok_or_else(|| std::io::Error::other("unknown member"))?;
    let upstream = TcpStream::connect(upstream_address).await?;
    let tls = match &state.tls {
        Some(tls) if super::tls::starts_tls(&client).await? => tls,
        Some(_) | None => return serve(client, upstream, member, state).await,
    };
    let client = tls.acceptor().accept(client).await?;
    let peer = client
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .cloned();
    let upstream = tls.connect(upstream, peer.as_ref()).await?;
    serve(client, upstream, member, state).await
}

async fn serve<C, U>(
    client: C,
    upstream: U,
    member: usize,
    state: Arc<State>,
) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Send + 'static,
    U: AsyncRead + AsyncWrite + Send + 'static,
{
    let connection = state.next_connection.fetch_add(1, Ordering::SeqCst);
    let (mut client_read, client_write) = tokio::io::split(client);
    let (upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let (to_client, to_client_rx) = mpsc::channel::<Frame>(64);
    let pending: PendingMap = Arc::default();
    let writer = tokio::spawn(write_frames(client_write, to_client_rx));
    let replies = tokio::spawn(forward_replies(
        upstream_read,
        to_client.clone(),
        Arc::clone(&pending),
        Arc::clone(&state),
    ));
    let mut app_name = None;
    let result = async {
        while let Some(frame) = Frame::read(&mut client_read)
            .await
            .map_err(std::io::Error::other)?
        {
            let Some(command) = command_of(&frame) else {
                upstream_write.write_all(&frame.to_bytes()?).await?;
                continue;
            };
            if app_name.is_none() {
                app_name = command
                    .get_document("client")
                    .ok()
                    .and_then(|c| c.get_document("application").ok())
                    .and_then(|a| a.get_str("name").ok())
                    .map(str::to_owned);
            }
            let seq = record(
                &state,
                connection,
                member,
                app_name.clone(),
                command.clone(),
            );
            let framing = if frame.op_code == wire::OP_MSG {
                Framing::OpMsg
            } else {
                Framing::Legacy
            };
            let action = take_fault(&state, &command, framing);
            let Some(action) = action else {
                lock(&pending).insert(
                    frame.request_id,
                    Pending {
                        seq,
                        transform: None,
                    },
                );
                upstream_write.write_all(&frame.to_bytes()?).await?;
                continue;
            };
            if action.close_connection {
                return Ok(());
            }
            if let Some(delay) = action.delay {
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = state.released.notified() => {}
                }
            }
            match action.reply {
                Some(reply) => {
                    set_reply(&state, seq, &reply);
                    let request_id = SYNTHETIC_REQUEST_ID.wrapping_add(frame.request_id);
                    let frame = Frame::reply(request_id, frame.request_id, &reply)
                        .ok_or_else(|| std::io::Error::other("cannot encode a fault reply"))?;
                    to_client.send(frame).await.map_err(std::io::Error::other)?;
                }
                None => {
                    lock(&pending).insert(
                        frame.request_id,
                        Pending {
                            seq,
                            transform: action.transform,
                        },
                    );
                    upstream_write.write_all(&frame.to_bytes()?).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    replies.abort();
    writer.abort();
    result
}

async fn write_frames<W: AsyncWrite>(
    client: W,
    mut frames: mpsc::Receiver<Frame>,
) -> std::io::Result<()> {
    let mut client = std::pin::pin!(client);
    while let Some(frame) = frames.recv().await {
        client.write_all(&frame.to_bytes()?).await?;
    }
    Ok(())
}

async fn forward_replies<R: AsyncRead>(
    upstream: R,
    to_client: mpsc::Sender<Frame>,
    pending: PendingMap,
    state: Arc<State>,
) -> std::io::Result<()> {
    let mut upstream = std::pin::pin!(upstream);
    while let Some(mut frame) = Frame::read(&mut upstream)
        .await
        .map_err(std::io::Error::other)?
    {
        let waiting = lock(&pending).remove(&frame.response_to);
        if let Some(mut doc) = frame.document() {
            let mut changed = rewrite_hello(&state, &mut doc);
            if let Some(transform) = waiting.as_ref().and_then(|p| p.transform.as_ref()) {
                transform.apply(&mut doc);
                changed = true;
            }
            if let Some(waiting) = &waiting {
                set_reply(&state, waiting.seq, &doc);
            }
            if changed {
                frame = frame
                    .with_document(&doc)
                    .ok_or_else(|| std::io::Error::other("cannot re-encode a reply"))?;
            }
        }
        if to_client.send(frame).await.is_err() {
            return Ok(());
        }
    }
    Ok(())
}

/// The command a client frame carries, driver envelope included. An OP_QUERY handshake gets
/// `$db` from its namespace.
fn command_of(frame: &Frame) -> Option<Document> {
    let mut command = frame.document()?;
    if frame.op_code == wire::OP_QUERY && !command.contains_key("$db") {
        command.insert("$db", frame.query_db()?);
    }
    Some(command)
}

fn record(
    state: &State,
    connection: u64,
    member: usize,
    app_name: Option<String>,
    command: Document,
) -> u64 {
    let seq = state.next_seq.fetch_add(1, Ordering::SeqCst);
    lock(&state.recording).push(Recorded {
        seq,
        connection,
        member,
        app_name,
        command,
        reply: None,
    });
    seq
}

fn set_reply(state: &State, seq: u64, reply: &Document) {
    if let Some(entry) = lock(&state.recording)
        .iter_mut()
        .rev()
        .find(|r| r.seq == seq)
    {
        entry.reply = Some(reply.clone());
    }
}

fn take_fault(state: &State, command: &Document, framing: Framing) -> Option<FaultAction> {
    lock(&state.faults)
        .iter_mut()
        .find_map(|rule| rule.take(command, framing))
}

/// Rewrites member addresses in a `hello` or `isMaster` reply to the proxy's addresses, and
/// removes `compression` so traffic stays plain OP_MSG. Returns whether it changed anything.
fn rewrite_hello(state: &State, doc: &mut Document) -> bool {
    let is_hello = doc.contains_key("hosts")
        && (doc.contains_key("isWritablePrimary") || doc.contains_key("ismaster"));
    if !is_hello {
        return false;
    }
    let map = lock(&state.host_map).clone();
    let rename = |host: &str| -> String {
        map.iter()
            .find(|(internal, _)| internal == host)
            .map_or_else(|| host.to_owned(), |(_, proxy)| proxy.clone())
    };
    for key in ["hosts", "passives", "arbiters"] {
        if let Ok(list) = doc.get_array_mut(key) {
            for host in list.iter_mut() {
                if let Bson::String(h) = host {
                    *h = rename(h);
                }
            }
        }
    }
    for key in ["primary", "me"] {
        if let Ok(host) = doc.get_str(key) {
            let renamed = rename(host);
            doc.insert(key, renamed);
        }
    }
    doc.remove("compression");
    true
}
