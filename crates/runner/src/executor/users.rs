//! `setup.mongod.users`: extra users of the replica set, with their password placeholders.
//!
//! A user whose `pwd` is a placeholder such as `<searchUserPassword>` gets a fixed password and a
//! password file in `/conformance`, named by `<searchUserPasswordFile>`. The reset drops every
//! extra user before the next scenario.

use std::collections::BTreeMap;

use bson::{Bson, doc};

use super::{Run, StepFailure};
use crate::mongot::{CONFORMANCE_DIR, ConformanceFile};
use crate::scenario::UserSetup;

const DEFAULT_DB: &str = "admin";
const PASSWORD_FILE_MODE: u32 = 0o600;

impl Run<'_, '_> {
    /// Creates the setup's users on the primary.
    pub(super) async fn create_users(&self) -> Result<(), StepFailure> {
        let placeholders = self.placeholders();
        for user in &self.scenario.setup.mongod.users {
            let roles = self.document(&crate::template::Template::Document(vec![(
                "roles".to_owned(),
                user.roles.clone(),
            )]))?;
            let mut command = doc! {
                "createUser": placeholders.fill(&user.user),
                "roles": roles.get("roles").cloned().unwrap_or(Bson::Array(Vec::new())),
                "writeConcern": { "w": "majority" },
            };
            if let Some(pwd) = &user.pwd {
                command.insert("pwd", placeholders.fill(pwd));
            }
            self.env
                .replset
                .command(user.db.as_deref().unwrap_or(DEFAULT_DB), command)
                .await
                .map_err(|e| {
                    StepFailure::infrastructure(format!("createUser {}: {e}", user.user))
                })?;
        }
        Ok(())
    }

    /// `<xPassword>` and `<xPasswordFile>` of each user whose `pwd` is such a placeholder.
    pub(super) fn user_placeholders(&self) -> BTreeMap<String, String> {
        self.password_users()
            .flat_map(|(name, user)| {
                [
                    (format!("<{name}>"), password(user)),
                    (format!("<{name}File>"), password_path(user)),
                ]
            })
            .collect()
    }

    /// The password files of the users with password placeholders, for `/conformance`.
    pub(super) fn user_password_files(&self) -> Vec<ConformanceFile> {
        self.password_users()
            .map(|(_, user)| ConformanceFile {
                path: password_file(user),
                content: password(user).into_bytes(),
                mode: PASSWORD_FILE_MODE,
            })
            .collect()
    }

    /// Users whose `pwd` is a placeholder, with the placeholder's name without brackets.
    fn password_users(&self) -> impl Iterator<Item = (&str, &UserSetup)> {
        self.scenario.setup.mongod.users.iter().filter_map(|user| {
            let name = user.pwd.as_deref()?.strip_prefix('<')?.strip_suffix('>')?;
            name.ends_with("Password").then_some((name, user))
        })
    }
}

/// A fixed password, so runs are reproducible.
fn password(user: &UserSetup) -> String {
    format!("{}-conformance-password", user.user)
}

fn password_file(user: &UserSetup) -> String {
    format!("{}.password", user.user)
}

fn password_path(user: &UserSetup) -> String {
    format!("{CONFORMANCE_DIR}/{}", password_file(user))
}
