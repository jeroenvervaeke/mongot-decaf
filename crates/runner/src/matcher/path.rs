use std::fmt;

use bson::Bson;

/// Where a value sits in a step result, written the way captures and goldens name it:
/// `reply.cursor.nextBatch.2` for positions, `reply.cursor.nextBatch[_id=1]` inside `$$unordered`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Path(Vec<Segment>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Key(String),
    Index(usize),
    Id(String),
}

impl Path {
    pub fn root(key: &str) -> Self {
        Self(vec![Segment::Key(key.to_owned())])
    }

    pub fn key(&self, key: &str) -> Self {
        self.with(Segment::Key(key.to_owned()))
    }

    pub fn index(&self, index: usize) -> Self {
        self.with(Segment::Index(index))
    }

    /// The path of an `$$unordered` element: by `_id` when it has one, else by position.
    pub fn element(&self, index: usize, element: &Bson) -> Self {
        match element.as_document().and_then(|d| d.get("_id")) {
            Some(id) => self.with(Segment::Id(id.clone().into_relaxed_extjson().to_string())),
            None => self.index(index),
        }
    }

    fn with(&self, segment: Segment) -> Self {
        let mut segments = self.0.clone();
        segments.push(segment);
        Self(segments)
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, segment) in self.0.iter().enumerate() {
            match segment {
                Segment::Key(k) if i == 0 => write!(f, "{k}")?,
                Segment::Key(k) => write!(f, ".{k}")?,
                Segment::Index(n) => write!(f, ".{n}")?,
                Segment::Id(id) => write!(f, "[_id={id}]")?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    #[test]
    fn renders_keys_positions_and_ids() {
        let p = Path::root("reply").key("cursor").key("nextBatch");
        assert_eq!(
            p.index(2).key("x").to_string(),
            "reply.cursor.nextBatch.2.x"
        );
        let element = Bson::Document(doc! { "_id": 1 });
        assert_eq!(
            p.element(0, &element).key("$searchScore").to_string(),
            "reply.cursor.nextBatch[_id=1].$searchScore"
        );
        let oid = Bson::Document(doc! { "_id": bson::oid::ObjectId::from_bytes([0; 12]) });
        assert_eq!(
            Path::root("a").element(0, &oid).to_string(),
            r#"a[_id={"$oid":"000000000000000000000000"}]"#
        );
    }
}
