use bson::{Bson, Document};

/// The value at a dotted path such as `reply.cursor.nextBatch.2.id`.
pub fn resolve<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    let mut parts = path.split('.');
    let mut current = doc.get(parts.next()?)?;
    for part in parts {
        current = if let Bson::Array(items) = current {
            items.get(part.parse::<usize>().ok()?)?
        } else {
            current.as_document()?.get(part)?
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    #[test]
    fn follows_keys_and_positions() {
        let d = doc! {"reply": {"cursor": {"firstBatch": [{"id": 1}, {"id": 2}]}}};
        assert_eq!(
            resolve(&d, "reply.cursor.firstBatch.1.id"),
            Some(&Bson::Int32(2))
        );
        assert_eq!(resolve(&d, "reply.cursor.firstBatch.5.id"), None);
        assert_eq!(resolve(&d, "reply.missing"), None);
    }

    #[test]
    fn keys_may_start_with_a_dollar() {
        let d = doc! {"last": {"pipeline": [{"$changeStream": {"startAfter": {"_data": "x"}}}]}};
        assert_eq!(
            resolve(&d, "last.pipeline.0.$changeStream.startAfter"),
            Some(&Bson::Document(doc! {"_data": "x"}))
        );
    }
}
