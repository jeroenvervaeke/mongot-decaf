//! MongoDB wire protocol frames as the proxy sees them.

use bson::{Bson, Document};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const OP_REPLY: i32 = 1;
pub const OP_QUERY: i32 = 2004;
pub const OP_MSG: i32 = 2013;
const HEADER_LEN: usize = 16;
const CHECKSUM_PRESENT: u32 = 1;
pub const MORE_TO_COME: u32 = 1 << 1;
/// The largest frame the proxy accepts, well above mongod's 48 MB message limit.
const MAX_FRAME: usize = 64 * 1024 * 1024;

/// One frame: its header fields and the bytes after the header.
#[derive(Debug, Clone)]
pub struct Frame {
    pub request_id: i32,
    pub response_to: i32,
    pub op_code: i32,
    pub body: Vec<u8>,
}

/// A frame that cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("frame length {0} is out of range")]
    Length(i32),
}

impl Frame {
    /// Reads one frame. Returns `None` at a clean end of stream.
    pub async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Self>, WireError> {
        let mut header = [0_u8; HEADER_LEN];
        match reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let [
            l0,
            l1,
            l2,
            l3,
            r0,
            r1,
            r2,
            r3,
            t0,
            t1,
            t2,
            t3,
            o0,
            o1,
            o2,
            o3,
        ] = header;
        let length = i32::from_le_bytes([l0, l1, l2, l3]);
        let body_len = usize::try_from(length)
            .ok()
            .and_then(|l| l.checked_sub(HEADER_LEN))
            .filter(|l| *l <= MAX_FRAME)
            .ok_or(WireError::Length(length))?;
        let mut body = vec![0_u8; body_len];
        reader.read_exact(&mut body).await?;
        Ok(Some(Self {
            request_id: i32::from_le_bytes([r0, r1, r2, r3]),
            response_to: i32::from_le_bytes([t0, t1, t2, t3]),
            op_code: i32::from_le_bytes([o0, o1, o2, o3]),
            body,
        }))
    }

    /// The frame as bytes on the wire.
    pub fn to_bytes(&self) -> std::io::Result<Vec<u8>> {
        let len = HEADER_LEN + self.body.len();
        let length = i32::try_from(len).map_err(std::io::Error::other)?;
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&self.request_id.to_le_bytes());
        out.extend_from_slice(&self.response_to.to_le_bytes());
        out.extend_from_slice(&self.op_code.to_le_bytes());
        out.extend_from_slice(&self.body);
        Ok(out)
    }

    /// The OP_MSG flag bits.
    pub fn flags(&self) -> u32 {
        match (self.op_code, self.body.get(..4)) {
            (OP_MSG, Some(&[a, b, c, d])) => u32::from_le_bytes([a, b, c, d]),
            _ => 0,
        }
    }

    /// The command document: the body section of an OP_MSG with its document sequences added
    /// as arrays, the query of an OP_QUERY, the first document of an OP_REPLY.
    pub fn document(&self) -> Option<Document> {
        match self.op_code {
            OP_MSG => {
                let (_, mut doc) = self.msg_body()?;
                for (identifier, docs) in self.msg_sequences()? {
                    doc.insert(
                        identifier,
                        docs.into_iter().map(Bson::Document).collect::<Vec<_>>(),
                    );
                }
                Some(doc)
            }
            OP_QUERY => {
                let rest = self.body.get(4..)?;
                let nul = rest.iter().position(|b| *b == 0)?;
                read_document(rest.get(nul + 1 + 8..)?)
            }
            OP_REPLY => read_document(self.body.get(20..)?),
            _ => None,
        }
    }

    /// The database an OP_QUERY addresses (`admin.$cmd` gives `admin`).
    pub fn query_db(&self) -> Option<String> {
        let rest = self.body.get(4..)?;
        let nul = rest.iter().position(|b| *b == 0)?;
        let name = String::from_utf8_lossy(rest.get(..nul)?).into_owned();
        name.split_once('.').map(|(db, _)| db.to_owned())
    }

    /// Replaces the command document, keeping other sections. Drops a checksum, which would
    /// no longer match.
    pub fn with_document(&self, doc: &Document) -> Option<Self> {
        let bytes = doc.to_vec().ok()?;
        let body = match self.op_code {
            OP_MSG => {
                let (range, _) = self.msg_body()?;
                let flags = self.flags() & !CHECKSUM_PRESENT;
                let end = if self.flags() & CHECKSUM_PRESENT != 0 {
                    self.body.len().checked_sub(4)?
                } else {
                    self.body.len()
                };
                let mut body = flags.to_le_bytes().to_vec();
                body.extend_from_slice(self.body.get(4..range.start)?);
                body.extend_from_slice(&bytes);
                body.extend_from_slice(self.body.get(range.end..end)?);
                body
            }
            OP_REPLY => {
                let mut body = self.body.get(..20)?.to_vec();
                body.extend_from_slice(&bytes);
                let first_len = document_len(self.body.get(20..)?)?;
                body.extend_from_slice(self.body.get(20 + first_len..)?);
                body
            }
            _ => return None,
        };
        Some(Self {
            body,
            ..self.clone()
        })
    }

    /// A reply frame with one body section.
    pub fn reply(request_id: i32, response_to: i32, doc: &Document) -> Option<Self> {
        let mut body = 0_u32.to_le_bytes().to_vec();
        body.push(0);
        body.extend_from_slice(&doc.to_vec().ok()?);
        Some(Self {
            request_id,
            response_to,
            op_code: OP_MSG,
            body,
        })
    }

    /// The kind 1 sections of an OP_MSG: identifier and documents.
    fn msg_sequences(&self) -> Option<Vec<(String, Vec<Document>)>> {
        let end = if self.flags() & CHECKSUM_PRESENT != 0 {
            self.body.len().checked_sub(4)?
        } else {
            self.body.len()
        };
        let mut sequences = Vec::new();
        let mut pos = 4;
        while pos < end {
            let kind = *self.body.get(pos)?;
            let start = pos + 1;
            let len = document_len(self.body.get(start..)?)?;
            if kind == 1 {
                let section = self.body.get(start + 4..start + len)?;
                let nul = section.iter().position(|b| *b == 0)?;
                let identifier = String::from_utf8_lossy(section.get(..nul)?).into_owned();
                let mut rest = section.get(nul + 1..)?;
                let mut docs = Vec::new();
                while !rest.is_empty() {
                    let doc_len = document_len(rest)?;
                    docs.push(read_document(rest)?);
                    rest = rest.get(doc_len..)?;
                }
                sequences.push((identifier, docs));
            }
            pos = start + len;
        }
        Some(sequences)
    }

    /// The byte range and value of the first kind 0 section of an OP_MSG.
    fn msg_body(&self) -> Option<(std::ops::Range<usize>, Document)> {
        let mut pos = 4;
        loop {
            let kind = *self.body.get(pos)?;
            let start = pos + 1;
            let len = document_len(self.body.get(start..)?)?;
            if kind == 0 {
                let doc = read_document(self.body.get(start..start + len)?)?;
                return Some((start..start + len, doc));
            }
            pos = start + len;
        }
    }
}

/// A command document without the fields the driver adds to every command.
pub fn strip_envelope(doc: &Document) -> Document {
    strip_envelope_except(doc, &[])
}

/// [`strip_envelope`], but keeps the envelope fields named in `keep`.
pub fn strip_envelope_except(doc: &Document, keep: &[&str]) -> Document {
    const ENVELOPE: &[&str] = &[
        "lsid",
        "txnNumber",
        "$clusterTime",
        "$readPreference",
        "apiVersion",
        "apiStrict",
        "apiDeprecationErrors",
        "signature",
    ];
    doc.iter()
        .filter(|(k, _)| keep.contains(&k.as_str()) || !ENVELOPE.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The namespace the command matchers use: `$db` plus the collection the command addresses.
pub fn command_ns(doc: &Document) -> Option<String> {
    let (name, value) = doc.iter().next()?;
    let db = doc.get_str("$db").ok()?;
    let collection = match (name.as_str(), value) {
        ("getMore", _) => doc.get_str("collection").ok(),
        (_, Bson::String(c)) => Some(c.as_str()),
        _ => None,
    };
    Some(match collection {
        Some(c) => format!("{db}.{c}"),
        None => db.to_owned(),
    })
}

/// The name of the first stage of an aggregate's pipeline.
pub fn pipeline0(doc: &Document) -> Option<String> {
    let stage = doc.get_array("pipeline").ok()?.first()?.as_document()?;
    stage.keys().next().cloned()
}

fn document_len(bytes: &[u8]) -> Option<usize> {
    let [a, b, c, d] = *bytes.get(..4)? else {
        return None;
    };
    usize::try_from(i32::from_le_bytes([a, b, c, d])).ok()
}

fn read_document(bytes: &[u8]) -> Option<Document> {
    let len = document_len(bytes)?;
    Document::from_reader(bytes.get(..len)?).ok()
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    #[test]
    fn keeps_only_the_named_envelope_fields() {
        let sent =
            doc! { "aggregate": "movies", "lsid": { "id": 1 }, "txnNumber": 2_i64, "$db": "test" };
        assert_eq!(
            strip_envelope_except(&sent, &["lsid"]),
            doc! { "aggregate": "movies", "lsid": { "id": 1 }, "$db": "test" }
        );
        assert_eq!(
            strip_envelope(&sent),
            doc! { "aggregate": "movies", "$db": "test" }
        );
    }

    #[rstest::rstest]
    #[case(doc! {"find": "movies", "$db": "test"}, Some("test.movies"))]
    #[case(doc! {"getMore": 5_i64, "collection": "movies", "$db": "test"}, Some("test.movies"))]
    #[case(doc! {"buildInfo": true, "$db": "admin"}, Some("admin"))]
    #[case(doc! {"aggregate": 1, "$db": "admin"}, Some("admin"))]
    #[case(doc! {"ping": 1}, None)]
    fn ns_is_db_plus_collection(#[case] cmd: Document, #[case] ns: Option<&str>) {
        assert_eq!(command_ns(&cmd).as_deref(), ns);
    }

    #[test]
    fn adds_document_sequences_to_the_command() {
        let mut frame = Frame::reply(1, 2, &doc! {"update": "serverState", "$db": "x"}).unwrap();
        let seq_doc = doc! {"q": {"_id": 1}}.to_vec().unwrap();
        frame.body.push(1);
        frame.body.extend_from_slice(
            &i32::try_from(4 + 8 + seq_doc.len() * 2)
                .unwrap()
                .to_le_bytes(),
        );
        frame.body.extend_from_slice(b"updates\0");
        frame.body.extend_from_slice(&seq_doc);
        frame.body.extend_from_slice(&seq_doc);
        assert_eq!(
            frame.document(),
            Some(
                doc! {"update": "serverState", "$db": "x", "updates": [{"q": {"_id": 1}}, {"q": {"_id": 1}}]}
            )
        );
    }

    #[test]
    fn replaces_the_body_of_an_op_msg_with_a_sequence_section() {
        let mut frame = Frame::reply(1, 2, &doc! {"a": 1}).unwrap();
        let seq_doc = doc! {"x": 1}.to_vec().unwrap();
        frame.body.push(1);
        frame
            .body
            .extend_from_slice(&i32::try_from(4 + 2 + seq_doc.len()).unwrap().to_le_bytes());
        frame.body.extend_from_slice(b"d\0");
        frame.body.extend_from_slice(&seq_doc);
        let replaced = frame.with_document(&doc! {"b": "longer value"}).unwrap();
        assert_eq!(
            replaced.document(),
            Some(doc! {"b": "longer value", "d": [{"x": 1}]})
        );
        assert_eq!(
            replaced.body.len(),
            frame.body.len() - 12 + doc! {"b": "longer value"}.to_vec().unwrap().len()
        );
    }
}
