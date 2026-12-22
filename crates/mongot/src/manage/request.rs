//! The `manageSearchIndex` request: the envelope mongod sends and the user's sub-command in it.

use std::fmt;

use bson::{Bson, Document};
use serde::Deserialize;
use serde::de::Error;

use crate::bsonx::{self, Context, Id, ParseError, Parsed};
use crate::definition::{self, IndexDefinition, IndexKind};
use crate::model::CatalogEntry;

/// In the order the reference names them in its errors.
const SUB_COMMANDS: [&str; 5] = ["createSearchIndexes", "listSearchIndexes", "$listSearchIndexes", "updateSearchIndex", "dropSearchIndex"];

/// The envelope, in the order the reference reads it. Fields mongod adds for itself are ignored.
#[derive(Deserialize)]
pub struct Request {
    #[serde(rename = "userCommand", deserialize_with = "bsonx::document")]
    user_command: Document,
    pub view: Option<UserView>,
    #[serde(rename = "$db")]
    pub db: String,
    /// The source collection, also when the command was sent to a view.
    #[serde(rename = "manageSearchIndex")]
    pub collection: String,
    #[serde(rename = "collectionUUID", deserialize_with = "bsonx::uuid")]
    pub collection_uuid: bson::Uuid,
}

/// The view the command was sent to. mongod resolves its pipeline; only create needs it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserView {
    pub name: String,
    #[serde(default, deserialize_with = "bsonx::documents")]
    pub effective_pipeline: Option<Vec<Document>>,
}

pub enum Command {
    /// The new indexes with their valid definitions.
    Create(Vec<(NewIndex, IndexDefinition)>),
    List(Target),
    Update(Target, Box<Update>),
    Drop(Target),
}

/// Declares the fields of one sub-command. The reference reads all five sub-command names
/// before it knows which one it has, so each of them is a known field of every sub-command.
macro_rules! sub_command {
    ($(#[$attribute:meta])* $name:ident { $($body:tt)* }) => {
        $(#[$attribute])*
        #[expect(dead_code, reason = "the sub-command names are only read to check their types")]
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct $name {
            create_search_indexes: Option<String>,
            list_search_indexes: Option<String>,
            #[serde(rename = "$listSearchIndexes", default, deserialize_with = "list_target")]
            aggregate: Option<Target>,
            update_search_index: Option<String>,
            drop_search_index: Option<String>,
            $($body)*
        }
    };
}

sub_command!(Create { indexes: Vec<NewIndex> });
sub_command!(
    /// The stand-alone list form, update and drop name their index next to the command.
    Targeted { id: Option<Id>, name: Option<String> }
);
sub_command!(Update {
    id: Option<Id>,
    name: Option<String>,
    /// Absent means the kind the index has.
    #[serde(rename = "type")]
    pub kind: Option<IndexKind>,
    #[serde(deserialize_with = "bsonx::document")]
    pub definition: Document,
});

/// One element of `indexes`.
#[derive(Deserialize)]
pub struct NewIndex {
    #[serde(rename = "type", default)]
    kind: IndexKind,
    /// The definition as the user wrote it.
    #[serde(deserialize_with = "bsonx::document")]
    pub definition: Document,
    /// `default` when absent.
    pub name: Option<String>,
}

/// The indexes a sub-command is about: those with this id and this name, where given.
#[derive(Deserialize)]
pub struct Target {
    id: Option<Id>,
    name: Option<String>,
}

impl Target {
    pub fn matches(&self, entry: &CatalogEntry) -> bool {
        self.id.is_none_or(|id| id.0 == entry.index_id) && self.name.as_ref().is_none_or(|name| *name == entry.key.index_name)
    }
}

/// `name <name>` or `id <hex>`, as the not-found error words it.
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.name, self.id) {
            (Some(name), _) => write!(f, "name {name}"),
            (None, Some(id)) => write!(f, "id {}", id.0),
            (None, None) => Ok(()),
        }
    }
}

impl Request {
    pub fn parse(body: &Document) -> Parsed<(Self, Command)> {
        let request: Request = bsonx::from_open_document(&Context::root(), body)?;
        let context = Context::root().child("userCommand");
        let given = |name: &&str| !matches!(request.user_command.get(*name), None | Some(Bson::Null));
        let command = match SUB_COMMANDS.map(|name| given(&name)) {
            [true, false, false, false, false] => {
                let create: Create = bsonx::from_document(&context, &request.user_command)?;
                let context = context.child("indexes");
                let mut indexes = Vec::new();
                for (position, new) in create.indexes.into_iter().enumerate() {
                    // The definition's errors are reported against the element.
                    let context = context.element(position);
                    let definition = definition::parse(new.kind, &new.definition, &context)?;
                    indexes.push((new, definition));
                }
                Command::Create(indexes)
            }
            [false, true, false, false, false] => Command::List(targeted(&context, &request.user_command, false)?),
            [false, false, true, false, false] => {
                let list: Targeted = bsonx::from_document(&context, &request.user_command)?;
                Command::List(list.aggregate.unwrap_or(Target { id: list.id, name: list.name }))
            }
            [false, false, false, true, false] => {
                let update: Update = bsonx::from_document(&context, &request.user_command)?;
                let target = exactly_one(&context, Target { id: update.id, name: update.name.clone() })?;
                Command::Update(target, Box::new(update))
            }
            [false, false, false, false, true] => Command::Drop(targeted(&context, &request.user_command, true)?),
            given => {
                let rule = if given.contains(&true) { "only one of [{}] may be present" } else { "one of [{}] must be present" };
                return Err(context.error(rule.replace("{}", &SUB_COMMANDS.join(", "))));
            }
        };
        let no_pipeline = |view: &UserView| view.effective_pipeline.is_none();
        if matches!(command, Command::Create(_)) && request.view.as_ref().is_some_and(no_pipeline) {
            return Err(ParseError::plain("View pipeline is required for the create operation"));
        }
        Ok((request, command))
    }

    /// The namespace named in errors: the view when the command was sent to one.
    pub fn namespace(&self) -> String {
        let name = self.view.as_ref().map_or(&self.collection, |view| &view.name);
        format!("{}.{name}", self.db)
    }
}

fn targeted(context: &Context, user_command: &Document, one: bool) -> Parsed<Target> {
    let command: Targeted = bsonx::from_document(context, user_command)?;
    let target = Target { id: command.id, name: command.name };
    if one { exactly_one(context, target) } else { Ok(target) }
}

fn exactly_one(context: &Context, target: Target) -> Parsed<Target> {
    match (&target.id, &target.name) {
        (None, None) => Err(context.error("one of [id, name] must be present")),
        (Some(_), Some(_)) => Err(context.error("only one of [id, name] may be present")),
        _ => Ok(target),
    }
}

/// The target of the `$listSearchIndexes` stage, which may name an index one way only.
fn list_target<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Target>, D::Error> {
    let target = Target::deserialize(deserializer)?;
    if target.id.is_some() && target.name.is_some() {
        return Err(D::Error::custom("at most one of [id, name] may be present"));
    }
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use bson::oid::ObjectId;
    use rstest::rstest;

    use super::*;

    fn request(user_command: Bson) -> Document {
        doc! {"manageSearchIndex": "movies", "$db": "test", "collectionUUID": bson::Uuid::new(), "userCommand": user_command, "lsid": {"id": 1}}
    }

    fn error_of(body: &Document) -> String {
        Request::parse(body).err().map(|e| e.to_string()).unwrap_or_default()
    }

    #[rstest]
    #[case(Bson::Null, "\"userCommand\" is required")]
    #[case(Bson::Int32(5), "\"userCommand\" must be a document")]
    #[case(doc! {}.into(), "\"userCommand\" one of [createSearchIndexes, listSearchIndexes, $listSearchIndexes, updateSearchIndex, dropSearchIndex] must be present")]
    #[case(doc! {"createSearchIndexes": "m", "dropSearchIndex": "m", "name": "default", "indexes": []}.into(), "\"userCommand\" only one of [createSearchIndexes, listSearchIndexes, $listSearchIndexes, updateSearchIndex, dropSearchIndex] may be present")]
    #[case(doc! {"createSearchIndexes": 5, "indexes": []}.into(), "\"userCommand.createSearchIndexes\" must be a string")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": [], "comment": "hi"}.into(), "\"userCommand\" unrecognized field \"comment\". Expected fields are: $listSearchIndexes, createSearchIndexes, dropSearchIndex, indexes, listSearchIndexes, updateSearchIndex")]
    #[case(doc! {"updateSearchIndex": "m", "name": "a", "definition": {}, "x": 1}.into(), "\"userCommand\" unrecognized field \"x\". Expected fields are: $listSearchIndexes, createSearchIndexes, definition, dropSearchIndex, id, listSearchIndexes, name, type, updateSearchIndex")]
    #[case(doc! {"createSearchIndexes": "m"}.into(), "\"userCommand.indexes\" is required")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": {"name": "x"}}.into(), "\"userCommand.indexes\" must be a array")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": [{"name": "a"}]}.into(), "\"userCommand.indexes[0].definition\" is required")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": [{"name": "a", "definition": "x"}]}.into(), "\"userCommand.indexes[0].definition\" must be a document")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": [{"type": "vector", "definition": {}}]}.into(), "\"userCommand.indexes[0].type\" must be one of [search, vectorSearch]")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": [{"definition": {"mappings": {}}, "fields": []}]}.into(), "\"userCommand.indexes[0]\" unrecognized field \"fields\". Expected fields are: definition, name, type")]
    #[case(doc! {"createSearchIndexes": "m", "indexes": [{"definition": {"mappings": {}}}, {"name": "b", "definition": {}}]}.into(), "\"userCommand.indexes[1].mappings\" is required")]
    #[case(doc! {"$listSearchIndexes": {"id": "65a0000000000000000000a1", "name": "a"}}.into(), "\"userCommand.$listSearchIndexes\" at most one of [id, name] may be present")]
    #[case(doc! {"$listSearchIndexes": {"type": "search"}}.into(), "\"userCommand.$listSearchIndexes\" unrecognized field \"type\". Expected fields are: id, name")]
    #[case(doc! {"$listSearchIndexes": {"id": "xyz"}}.into(), "\"userCommand.$listSearchIndexes.id\" is invalid ObjectId format")]
    #[case(doc! {"updateSearchIndex": "m", "definition": {}}.into(), "\"userCommand\" one of [id, name] must be present")]
    #[case(doc! {"updateSearchIndex": "m", "name": "a"}.into(), "\"userCommand.definition\" is required")]
    #[case(doc! {"updateSearchIndex": "m", "name": "a", "type": "knn", "definition": {}}.into(), "\"userCommand.type\" must be one of [search, vectorSearch]")]
    #[case(doc! {"dropSearchIndex": "m"}.into(), "\"userCommand\" one of [id, name] must be present")]
    #[case(doc! {"dropSearchIndex": "m", "id": ObjectId::new(), "name": "a"}.into(), "\"userCommand\" only one of [id, name] may be present")]
    #[case(doc! {"dropSearchIndex": "m", "id": 42}.into(), "\"userCommand.id\" must be a ObjectId")]
    fn rejects_a_malformed_user_command(#[case] user_command: Bson, #[case] message: &str) {
        assert_eq!(error_of(&request(user_command)), message);
    }

    #[rstest]
    #[case("collectionUUID", Bson::Null, "\"collectionUUID\" is required")]
    #[case("collectionUUID", Bson::String("not-a-uuid".into()), "\"collectionUUID\" Invalid UUID string: not-a-uuid")]
    #[case("collectionUUID", Bson::Binary(bson::Binary { subtype: bson::spec::BinarySubtype::UuidOld, bytes: vec![0; 16] }), "\"collectionUUID\" must be a UUID")]
    #[case("$db", Bson::Null, "\"$db\" is required")]
    #[case("$db", Bson::Int32(1), "\"$db\" must be a string")]
    #[case("manageSearchIndex", Bson::Boolean(true), "\"manageSearchIndex\" must be a string")]
    #[case("view", doc! {"name": "v", "effectivePipeline": [], "viewOn": "m"}.into(), "\"view\" unrecognized field \"viewOn\". Expected fields are: effectivePipeline, name")]
    #[case("view", doc! {"effectivePipeline": []}.into(), "\"view.name\" is required")]
    fn rejects_a_malformed_envelope(#[case] field: &str, #[case] value: Bson, #[case] message: &str) {
        let mut body = request(doc! {"$listSearchIndexes": {}}.into());
        body.insert(field, value);
        assert_eq!(error_of(&body), message);
    }

    #[test]
    fn create_on_a_view_needs_the_pipeline() {
        let mut body = request(doc! {"createSearchIndexes": "v", "indexes": []}.into());
        body.insert("view", doc! {"name": "v"});
        assert_eq!(error_of(&body), "View pipeline is required for the create operation");
    }

    #[rstest]
    #[case(doc! {"listSearchIndexes": "movies", "name": "a"}, "name a")]
    #[case(doc! {"$listSearchIndexes": {"id": "65a0000000000000000000a1"}}, "id 65a0000000000000000000a1")]
    #[case(doc! {"dropSearchIndex": "movies", "id": ObjectId::parse_str("65a0000000000000000000a1").unwrap()}, "id 65a0000000000000000000a1")]
    fn reads_the_target_of_a_sub_command(#[case] user_command: Document, #[case] target: &str) {
        let Ok((_, Command::List(found) | Command::Drop(found))) = Request::parse(&request(user_command.into())) else {
            panic!("not a list or drop command");
        };
        assert_eq!(found.to_string(), target);
    }
}
