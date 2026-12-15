use std::time::Duration;

use bson::{Bson, Document, doc};
use mongodb::Client;

use super::{COMMAND_TIMEOUT, Member, ReplicaSet};

/// A command on the replica set that failed.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("driver error: {0}")]
    Driver(#[source] mongodb::error::Error),
    #[error("command {command} timed out after {timeout:?}")]
    Timeout { command: String, timeout: Duration },
    #[error("command {command} reported write errors: {errors}")]
    WriteErrors { command: String, errors: String },
    #[error("no primary within {0:?}")]
    NoPrimary(Duration),
    #[error("no member is in state {0}")]
    NoMember(&'static str),
}

impl ReplicaSet {
    /// A direct client to the current primary.
    pub async fn primary_client(&self) -> Result<Client, CommandError> {
        Ok(self.primary().await?.client.clone())
    }

    /// The current primary.
    pub async fn primary(&self) -> Result<&Member, CommandError> {
        for member in self.members.iter().filter(|m| m.running) {
            if is_primary(&member.client).await {
                return Ok(member);
            }
        }
        Err(CommandError::NoMember("PRIMARY"))
    }

    /// Polls until a member reports itself writable primary.
    pub async fn wait_for_primary(&self, timeout: Duration) -> Result<&Member, CommandError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Ok(member) = self.primary().await {
                return Ok(member);
            }
            if tokio::time::Instant::now() > deadline {
                return Err(CommandError::NoPrimary(timeout));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Runs a command on the primary's `admin` database.
    pub async fn admin_command(&self, command: Document) -> Result<Document, CommandError> {
        self.command("admin", command).await
    }

    /// Runs a command on the primary and fails on `writeErrors` and `writeConcernError`.
    pub async fn command(&self, db: &str, command: Document) -> Result<Document, CommandError> {
        let client = self.primary_client().await?;
        run(&client, db, command).await
    }

    /// Runs a command on every member, each with a direct connection.
    pub async fn command_on_all(
        &self,
        db: &str,
        command: &Document,
    ) -> Result<Vec<Document>, CommandError> {
        let mut replies = Vec::with_capacity(self.members.len());
        for member in self.members.iter().filter(|m| m.running) {
            replies.push(run(&member.client, db, command.clone()).await?);
        }
        Ok(replies)
    }
}

/// Runs one command with the command timeout and checks for write errors.
pub(super) async fn run(
    client: &Client,
    db: &str,
    command: Document,
) -> Result<Document, CommandError> {
    let name = command.keys().next().cloned().unwrap_or_default();
    let reply = tokio::time::timeout(COMMAND_TIMEOUT, client.database(db).run_command(command))
        .await
        .map_err(|_elapsed| CommandError::Timeout {
            command: name.clone(),
            timeout: COMMAND_TIMEOUT,
        })?
        .map_err(CommandError::Driver)?;
    for key in ["writeErrors", "writeConcernError"] {
        if let Some(errors) = reply.get(key) {
            return Err(CommandError::WriteErrors {
                command: name,
                errors: errors.clone().into_relaxed_extjson().to_string(),
            });
        }
    }
    Ok(reply)
}

async fn is_primary(client: &Client) -> bool {
    let hello = tokio::time::timeout(
        Duration::from_secs(5),
        client.database("admin").run_command(doc! { "hello": 1 }),
    )
    .await;
    matches!(hello, Ok(Ok(reply)) if reply.get("isWritablePrimary") == Some(&Bson::Boolean(true)))
}
