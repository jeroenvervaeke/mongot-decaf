use std::time::Duration;

use bson::{Bson, Document, doc};

use super::{CommandError, MONGOT_USER, ROOT_USER, ReplicaSet};

/// Databases that a reset keeps.
const SYSTEM_DATABASES: &[&str] = &["admin", "local", "config"];

impl ReplicaSet {
    /// Restores the state every scenario starts from: drops every non-system database, restores
    /// changed server parameters and drops every user except the runner's and mongot's.
    pub async fn reset(&mut self) -> Result<(), ResetError> {
        if self.members.iter().any(|m| !m.running) {
            self.start_members(super::Target::All).await?;
        }
        self.wait_for_primary(Duration::from_secs(60)).await?;
        self.restore_parameters().await?;
        self.remove_query_settings().await?;
        let databases = self
            .admin_command(doc! { "listDatabases": 1, "nameOnly": true })
            .await?;
        for db in databases
            .get_array("databases")
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let name = db
                .as_document()
                .and_then(|d| d.get_str("name").ok())
                .unwrap_or_default();
            if !name.is_empty() && !SYSTEM_DATABASES.contains(&name) {
                self.drop_database(name).await?;
            }
        }
        self.drop_extra_users().await?;
        Ok(self.ensure_mongot_user().await?)
    }

    /// Runs `setParameter` on every member, after remembering the old values for the reset.
    pub async fn set_parameters(
        &mut self,
        command: &Document,
    ) -> Result<Vec<Document>, CommandError> {
        for (name, _) in command.iter().filter(|(k, _)| k.as_str() != "setParameter") {
            if self.changed_parameters.iter().any(|(n, _)| n == name) {
                continue;
            }
            let current = self
                .admin_command(doc! { "getParameter": 1, name.as_str(): 1 })
                .await?;
            if let Some(value) = current.get(name) {
                self.changed_parameters.push((name.clone(), value.clone()));
            }
        }
        self.command_on_all("admin", command).await
    }

    /// Runs an admin command on the primary, remembering query settings for the reset.
    pub async fn run_admin_command(&mut self, command: Document) -> Result<Document, CommandError> {
        if command.keys().next().map(String::as_str) == Some("setQuerySettings") {
            self.query_settings_set = true;
        }
        self.admin_command(command).await
    }

    async fn remove_query_settings(&mut self) -> Result<(), CommandError> {
        if !self.query_settings_set {
            return Ok(());
        }
        let listed = self
            .admin_command(
                doc! { "aggregate": 1, "pipeline": [{ "$querySettings": {} }], "cursor": {} },
            )
            .await?;
        let settings = listed
            .get_document("cursor")
            .and_then(|c| c.get_array("firstBatch"))
            .map(Vec::as_slice)
            .unwrap_or_default();
        for hash in settings
            .iter()
            .filter_map(|s| s.as_document()?.get_str("queryShapeHash").ok())
        {
            self.admin_command(doc! { "removeQuerySettings": hash })
                .await?;
        }
        self.query_settings_set = false;
        Ok(())
    }

    async fn restore_parameters(&mut self) -> Result<(), CommandError> {
        if self.changed_parameters.is_empty() {
            return Ok(());
        }
        let mut command = doc! { "setParameter": 1 };
        for (name, value) in self.changed_parameters.drain(..) {
            command.insert(name, value);
        }
        self.command_on_all("admin", &command).await.map(drop)
    }

    async fn drop_extra_users(&self) -> Result<(), CommandError> {
        let users = self
            .admin_command(doc! { "usersInfo": { "forAllDBs": true } })
            .await?;
        for user in users
            .get_array("users")
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let Some(user) = user.as_document() else {
                continue;
            };
            let (Ok(name), Ok(db)) = (user.get_str("user"), user.get_str("db")) else {
                continue;
            };
            let keep = db == "admin" && (name == ROOT_USER || name == MONGOT_USER);
            if !keep {
                self.command(
                    db,
                    doc! { "dropUser": name, "writeConcern": { "w": "majority" } },
                )
                .await?;
            }
        }
        Ok(())
    }
}

/// A reset that failed.
#[derive(Debug, thiserror::Error)]
pub enum ResetError {
    #[error(transparent)]
    Command(#[from] CommandError),
    #[error("cannot restart stopped members: {0}")]
    Members(#[from] super::MemberError),
}

/// A server parameter's name and the value it had before a scenario changed it.
pub(super) type ChangedParameter = (String, Bson);
