use std::time::Duration;

use bson::{Bson, Document, doc};

use super::{Run, StepFailure};
use crate::matcher::{GoldenValues, Matcher, Path};
use crate::namespace::Namespace;
use crate::proxy::wire;
use crate::proxy::{CommandMatcher, FaultAction, FaultRule, Recorded, Remaining, Transform};
use crate::render;
use crate::replset::{Target, UpdateSpec, WriteOp};
use crate::scenario::{ExpectReceived, Fault, FindStep, Member, MongodStep, Times};
use crate::template::{Operator, Template};

impl Run<'_, '_> {
    pub(super) async fn mongod(
        &mut self,
        index: usize,
        step: &MongodStep,
    ) -> Result<Document, StepFailure> {
        match step {
            MongodStep::Insert { .. }
            | MongodStep::InsertGenerated { .. }
            | MongodStep::Update { .. }
            | MongodStep::Replace { .. }
            | MongodStep::Delete { .. } => {
                let op = self.write_op(step)?;
                self.env.replset.write(&op).await.map_err(infra)?;
            }
            MongodStep::Transaction(steps) => {
                let ops = steps
                    .iter()
                    .map(|s| self.write_op(s))
                    .collect::<Result<Vec<_>, _>>()?;
                self.env.replset.transaction(&ops).await.map_err(infra)?;
            }
            MongodStep::DropCollection { ns } => {
                self.env.replset.drop_collection(ns).await.map_err(infra)?
            }
            MongodStep::RenameCollection {
                from,
                to,
                drop_target,
            } => {
                self.env
                    .replset
                    .rename_collection(from, to, *drop_target)
                    .await
                    .map_err(infra)?;
            }
            MongodStep::DropDatabase { db } => {
                self.env.replset.drop_database(db).await.map_err(infra)?
            }
            MongodStep::StepDown(options) => {
                let options = self.document(options)?;
                self.env.replset.step_down(options).await.map_err(infra)?;
            }
            MongodStep::TruncateOplogBefore(when) => {
                if when != "now" {
                    return Err(StepFailure::scenario(format!(
                        "truncateOplogBefore: {when}; only `now` exists"
                    )));
                }
                self.env.replset.truncate_oplog().await.map_err(infra)?;
            }
            MongodStep::Find(find) => return self.find(find).await,
            MongodStep::AdminCommand(command) => {
                let command = self.document(command)?;
                if !command.contains_key("setParameter") {
                    let reply = self
                        .env
                        .replset
                        .run_admin_command(command)
                        .await
                        .map_err(infra)?;
                    return Ok(doc! { "reply": reply });
                }
                let replies = self
                    .env
                    .replset
                    .set_parameters(&command)
                    .await
                    .map_err(infra)?;
                return Ok(doc! { "replies": replies });
            }
            MongodStep::StopMember(member) => {
                self.env
                    .replset
                    .stop_members(target(*member))
                    .await
                    .map_err(infra)?;
            }
            MongodStep::StartMember(member) => self.start_members(target(*member)).await?,
            MongodStep::RestartMember(member) => {
                self.env
                    .replset
                    .stop_members(target(*member))
                    .await
                    .map_err(infra)?;
                self.start_members(Target::All).await?;
            }
            MongodStep::ClearFaults(_) => self.env.proxy.clear_faults(),
            MongodStep::Mark(name) => self.env.proxy.mark(name),
            MongodStep::Fault(fault) => self.arm(fault)?,
            MongodStep::ExpectReceived(expect) => {
                let (result, seen) = self.expect_received(index, expect).await?;
                self.keep_goldens(index, seen);
                return Ok(result);
            }
        }
        Ok(Document::new())
    }

    fn write_op(&self, step: &MongodStep) -> Result<WriteOp, StepFailure> {
        Ok(match step {
            MongodStep::Insert { ns, docs } => WriteOp::Insert {
                ns: ns.clone(),
                docs: docs
                    .iter()
                    .map(|d| self.document(d))
                    .collect::<Result<_, _>>()?,
            },
            MongodStep::InsertGenerated { ns, count, doc } => WriteOp::Insert {
                ns: ns.clone(),
                docs: self.generated(doc, *count)?,
            },
            MongodStep::Update {
                ns,
                filter,
                update,
                multi,
            } => {
                let update = match render::render(update, &self.captures).map_err(scenario)? {
                    Bson::Document(d) => UpdateSpec::Document(d),
                    Bson::Array(stages) => UpdateSpec::Pipeline(
                        stages
                            .into_iter()
                            .map(|s| {
                                s.as_document().cloned().ok_or_else(|| {
                                    StepFailure::scenario(format!(
                                        "pipeline stage {s} is not a document"
                                    ))
                                })
                            })
                            .collect::<Result<_, _>>()?,
                    ),
                    other @ (Bson::Double(_)
                    | Bson::String(_)
                    | Bson::Boolean(_)
                    | Bson::Null
                    | Bson::RegularExpression(_)
                    | Bson::JavaScriptCode(_)
                    | Bson::JavaScriptCodeWithScope(_)
                    | Bson::Int32(_)
                    | Bson::Int64(_)
                    | Bson::Timestamp(_)
                    | Bson::Binary(_)
                    | Bson::ObjectId(_)
                    | Bson::DateTime(_)
                    | Bson::Symbol(_)
                    | Bson::Decimal128(_)
                    | Bson::Undefined
                    | Bson::MaxKey
                    | Bson::MinKey
                    | Bson::DbPointer(_)) => {
                        return Err(StepFailure::scenario(format!(
                            "update {other} is neither a document nor a pipeline"
                        )));
                    }
                };
                WriteOp::Update {
                    ns: ns.clone(),
                    filter: self.document(filter)?,
                    update,
                    multi: *multi,
                }
            }
            MongodStep::Replace { ns, filter, doc } => WriteOp::Replace {
                ns: ns.clone(),
                filter: self.document(filter)?,
                doc: self.document(doc)?,
            },
            MongodStep::Delete { ns, filter } => WriteOp::Delete {
                ns: ns.clone(),
                filter: self.document(filter)?,
            },
            MongodStep::Transaction(_)
            | MongodStep::DropCollection { .. }
            | MongodStep::RenameCollection { .. }
            | MongodStep::DropDatabase { .. }
            | MongodStep::StepDown(_)
            | MongodStep::TruncateOplogBefore(_)
            | MongodStep::Find(_)
            | MongodStep::AdminCommand(_)
            | MongodStep::StopMember(_)
            | MongodStep::StartMember(_)
            | MongodStep::RestartMember(_)
            | MongodStep::ClearFaults(_)
            | MongodStep::Mark(_)
            | MongodStep::Fault(_)
            | MongodStep::ExpectReceived(_) => {
                return Err(StepFailure::scenario(
                    "a transaction holds only insert, update, replace and delete",
                ));
            }
        })
    }

    async fn start_members(&mut self, target: Target) -> Result<(), StepFailure> {
        self.env
            .replset
            .start_members(target)
            .await
            .map_err(infra)?;
        self.sync_proxy_upstreams();
        Ok(())
    }

    /// Points the proxy at every member's current host port; `docker start` publishes a member on
    /// a new one.
    pub(super) fn sync_proxy_upstreams(&self) {
        for (index, member) in self.env.replset.members().iter().enumerate() {
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], member.host_port));
            self.env.proxy.set_upstream(index, address);
        }
    }

    async fn find(&self, find: &FindStep) -> Result<Document, StepFailure> {
        let ns = match (&find.ns, &find.db, &find.collection) {
            (Some(ns), None, None) => ns.clone(),
            (None, Some(db), Some(collection)) => {
                let rendered = render::render(collection, &self.captures).map_err(scenario)?;
                let name = rendered.as_str().ok_or_else(|| {
                    StepFailure::scenario(format!("find collection {rendered} is not a string"))
                })?;
                Namespace::try_from(format!("{db}.{name}")).map_err(scenario)?
            }
            _ => {
                return Err(StepFailure::scenario(
                    "find needs either ns or db and collection",
                ));
            }
        };
        let filter = self.document(&find.filter)?;
        let docs = self.env.replset.find(&ns, filter).await.map_err(infra)?;
        Ok(doc! { "docs": docs })
    }

    fn arm(&self, fault: &Fault) -> Result<(), StepFailure> {
        let reply = fault.reply.as_ref().map(|r| self.document(r)).transpose()?;
        let transform = fault
            .transform_reply
            .as_ref()
            .map(|t| {
                let set = t
                    .set
                    .iter()
                    .map(|(path, value)| {
                        Ok((
                            path.clone(),
                            render::render(value, &self.captures).map_err(scenario)?,
                        ))
                    })
                    .collect::<Result<Vec<_>, StepFailure>>()?;
                Ok::<_, StepFailure>(Transform {
                    set,
                    unset: t.unset.clone(),
                })
            })
            .transpose()?;
        self.env.proxy.arm(FaultRule {
            matcher: CommandMatcher::new(fault.matcher.clone(), self.captures.clone()),
            remaining: match fault.times {
                Times::Count(n) => Remaining::Count(n),
                Times::Always => Remaining::Always,
            },
            action: FaultAction {
                delay: fault.delay_ms.map(Duration::from_millis),
                reply,
                close_connection: fault.close_connection,
                transform,
            },
        });
        Ok(())
    }

    /// The commands recorded since a mark that match, checked for count, first and last.
    /// Returns `{count, first, last}` for captures, and the golden values seen in step `index`.
    async fn expect_received(
        &self,
        index: usize,
        expect: &ExpectReceived,
    ) -> Result<(Document, GoldenValues), StepFailure> {
        let since = match &expect.since {
            Some(mark) => self
                .env
                .proxy
                .mark_seq(mark)
                .ok_or_else(|| StepFailure::scenario(format!("no mark named `{mark}`")))?,
            None => 0,
        };
        let (role, template) = split_member(&expect.matcher)?;
        let member_filter = match role {
            Some(role) => Some((role, self.primary_index().await?)),
            None => None,
        };
        let matcher = CommandMatcher::new(template, self.captures.clone());
        let matching: Vec<Recorded> = self
            .env
            .proxy
            .recorded_since(since)
            .into_iter()
            .filter(|r| {
                matcher.matches(&r.command)
                    && member_filter.is_none_or(|(role, primary)| role.includes(r.member, primary))
            })
            .collect();
        let empty = GoldenValues::new();
        let check = Matcher::new(&self.captures, self.golden_mode(index, &empty));
        let mut seen = GoldenValues::new();
        let count = i64::try_from(matching.len()).map_err(scenario)?;
        if let Some(expected) = &expect.count {
            check
                .check_number(expected, count, &Path::root("count"))
                .map_err(|m| self.received_mismatch(m, &matching))?;
        }
        let mut result = doc! { "count": count };
        for (key, template, recorded) in [
            ("first", &expect.first, matching.first()),
            ("last", &expect.last, matching.last()),
        ] {
            let named = template.as_ref().map(top_level_keys).unwrap_or_default();
            let command =
                recorded.map(|r| Bson::Document(wire::strip_envelope_except(&r.command, &named)));
            if let Some(expected) = template {
                let checked = check
                    .check(
                        &super::expect::as_partial(expected),
                        command.as_ref(),
                        &Path::root(key),
                    )
                    .map_err(|m| self.received_mismatch(m, &matching))?;
                seen.extend(checked);
            }
            if let Some(command) = command {
                result.insert(key, command);
            }
        }
        Ok((result, seen))
    }

    /// The index of the member that is primary now.
    async fn primary_index(&self) -> Result<usize, StepFailure> {
        let primary = self.env.replset.primary().await.map_err(infra)?;
        self.env
            .replset
            .members()
            .iter()
            .position(|m| m.container == primary.container)
            .ok_or_else(|| infra("the primary is not one of the members"))
    }

    fn received_mismatch(
        &self,
        mismatch: crate::matcher::Mismatch,
        matching: &[Recorded],
    ) -> StepFailure {
        let mut failure = StepFailure::mismatch(mismatch);
        let shown: Vec<String> = matching
            .iter()
            .rev()
            .take(5)
            .map(|r| wire::strip_envelope(&r.command).to_string())
            .collect();
        failure.context = format!(
            "{} matching commands; the last ones:\n  {}",
            matching.len(),
            shown.join("\n  ")
        );
        failure
    }

    pub(super) fn document(&self, template: &Template) -> Result<Document, StepFailure> {
        render::render_document(template, &self.captures).map_err(scenario)
    }
}

fn target(member: Member) -> Target {
    match member {
        Member::Primary => Target::Primary,
        Member::Secondary => Target::Secondary,
        Member::All => Target::All,
    }
}

fn infra(error: impl std::fmt::Display) -> StepFailure {
    StepFailure::infrastructure(error.to_string())
}

fn scenario(error: impl std::fmt::Display) -> StepFailure {
    StepFailure::scenario(error.to_string())
}

/// The keys an expected command names at its top level, so the envelope fields among them are
/// kept for matching.
fn top_level_keys(template: &Template) -> Vec<&str> {
    let entries = match template {
        Template::Document(entries) => entries,
        Template::Op(op) => {
            let Operator::Partial(entries) = op.as_ref() else {
                return Vec::new();
            };
            entries
        }
        Template::Scalar(_) | Template::Array(_) => return Vec::new(),
    };
    entries.iter().map(|(k, _)| k.as_str()).collect()
}

/// The member role an `expectReceived` match names with `member`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberRole {
    Primary,
    Secondary,
}

impl MemberRole {
    /// Whether a command that reached `member` fits the role, given the current primary.
    fn includes(self, member: usize, primary: usize) -> bool {
        match self {
            Self::Primary => member == primary,
            Self::Secondary => member != primary,
        }
    }
}

/// Takes the `member` key out of a command matcher: it names the member the command reached,
/// which the command body does not carry.
fn split_member(template: &Template) -> Result<(Option<MemberRole>, Template), StepFailure> {
    let Template::Document(entries) = template else {
        return Ok((None, template.clone()));
    };
    let mut role = None;
    let mut rest = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        if key != "member" {
            rest.push((key.clone(), value.clone()));
            continue;
        }
        let name = if let Template::Scalar(Bson::String(name)) = value {
            name.as_str()
        } else {
            ""
        };
        role = Some(match name {
            "primary" => MemberRole::Primary,
            "secondary" => MemberRole::Secondary,
            _ => {
                return Err(StepFailure::scenario(format!(
                    "match.member must be primary or secondary, not {value:?}"
                )));
            }
        });
    }
    Ok((role, Template::Document(rest)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(src: &str) -> Template {
        Template::from_yaml(&serde_norway::from_str(src).unwrap()).unwrap()
    }

    #[test]
    fn split_member_takes_the_role_out_of_the_matcher() {
        let (role, rest) =
            split_member(&template("{command: aggregate, member: secondary}")).unwrap();
        assert_eq!(role, Some(MemberRole::Secondary));
        let Template::Document(entries) = rest else {
            panic!("not a document");
        };
        assert_eq!(
            entries.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["command"]
        );
    }

    #[test]
    fn split_member_rejects_an_unknown_role() {
        assert!(split_member(&template("{member: arbiter}")).is_err());
    }

    #[test]
    fn roles_compare_with_the_current_primary() {
        assert!(MemberRole::Primary.includes(1, 1));
        assert!(!MemberRole::Primary.includes(0, 1));
        assert!(MemberRole::Secondary.includes(0, 1));
        assert!(!MemberRole::Secondary.includes(1, 1));
    }
}
