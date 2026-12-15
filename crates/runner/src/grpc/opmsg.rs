//! OP_MSG frames, as `mongod` sends them to mongot on `mongodb.CommandService`.

use bson::{Bson, Document, doc};

const OP_MSG: i32 = 2013;
const HEADER_LEN: usize = 16;

/// A command that cannot be framed.
#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("cannot encode the command as BSON: {0}")]
    Bson(#[from] bson::error::Error),
    #[error("a frame of {0} bytes does not fit the int32 messageLength")]
    TooLarge(usize),
}

/// Encodes `body` as an OP_MSG frame with one kind 0 section.
pub fn encode(body: &Document, request_id: i32) -> Result<Vec<u8>, EncodeError> {
    let bson = body.to_vec()?;
    let len = HEADER_LEN + 4 + 1 + bson.len();
    let message_length = i32::try_from(len).map_err(|_overflow| EncodeError::TooLarge(len))?;
    let mut frame = Vec::with_capacity(len);
    frame.extend_from_slice(&message_length.to_le_bytes());
    frame.extend_from_slice(&request_id.to_le_bytes());
    frame.extend_from_slice(&0_i32.to_le_bytes());
    frame.extend_from_slice(&OP_MSG.to_le_bytes());
    frame.extend_from_slice(&0_u32.to_le_bytes());
    frame.push(0);
    frame.extend_from_slice(&bson);
    Ok(frame)
}

/// A decoded OP_MSG reply frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub message_length: i32,
    pub request_id: i32,
    pub response_to: i32,
    pub op_code: i32,
    pub flag_bits: u32,
    pub sections: Vec<Section>,
}

/// One section of an OP_MSG frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Section {
    Body(Document),
    Sequence {
        identifier: String,
        documents: Vec<Document>,
    },
}

/// A reply frame that is not a well-formed OP_MSG.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("frame of {0} bytes is shorter than its header")]
    Short(usize),
    #[error("unknown section kind {0}")]
    SectionKind(u8),
    #[error("truncated section")]
    Truncated,
    #[error("invalid BSON in a section: {0}")]
    Bson(#[from] bson::error::Error),
}

impl Frame {
    /// Decodes a reply frame. Checksums are not verified.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader { bytes, pos: 0 };
        let message_length = r.i32().ok_or(DecodeError::Short(bytes.len()))?;
        let request_id = r.i32().ok_or(DecodeError::Short(bytes.len()))?;
        let response_to = r.i32().ok_or(DecodeError::Short(bytes.len()))?;
        let op_code = r.i32().ok_or(DecodeError::Short(bytes.len()))?;
        let flag_bits = r.u32().ok_or(DecodeError::Short(bytes.len()))?;
        let checksum_len = if flag_bits & 1 == 1 { 4 } else { 0 };
        let end = bytes.len().saturating_sub(checksum_len);
        let mut sections = Vec::new();
        while r.pos < end {
            sections.push(r.section()?);
        }
        Ok(Self {
            message_length,
            request_id,
            response_to,
            op_code,
            flag_bits,
            sections,
        })
    }

    /// The first body section, which is the command reply.
    pub fn body(&self) -> Option<&Document> {
        self.sections.iter().find_map(|s| match s {
            Section::Body(d) => Some(d),
            Section::Sequence { .. } => None,
        })
    }

    /// The frame as a document, the shape `expect.opMsg` matches.
    pub fn to_document(&self) -> Document {
        let sections: Vec<Bson> = self
            .sections
            .iter()
            .map(|s| match s {
                Section::Body(body) => Bson::Document(doc! { "kind": 0, "body": body.clone() }),
                Section::Sequence {
                    identifier,
                    documents,
                } => Bson::Document(doc! {
                    "kind": 1,
                    "identifier": identifier.clone(),
                    "documents": documents.iter().cloned().map(Bson::Document).collect::<Vec<_>>(),
                }),
            })
            .collect();
        doc! {
            "messageLength": self.message_length,
            "requestId": self.request_id,
            "responseTo": self.response_to,
            "opCode": self.op_code,
            "flagBits": i32::from_le_bytes(self.flag_bits.to_le_bytes()),
            "sections": sections,
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let slice = self.bytes.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(slice)
    }

    fn i32(&mut self) -> Option<i32> {
        self.take(4)
            .and_then(|b| b.try_into().ok())
            .map(i32::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_le_bytes)
    }

    fn document(&mut self) -> Result<Document, DecodeError> {
        let len = self
            .bytes
            .get(self.pos..self.pos + 4)
            .and_then(|b| b.try_into().ok())
            .map(i32::from_le_bytes)
            .and_then(|l| usize::try_from(l).ok())
            .ok_or(DecodeError::Truncated)?;
        let raw = self.take(len).ok_or(DecodeError::Truncated)?;
        Ok(Document::from_reader(raw)?)
    }

    fn section(&mut self) -> Result<Section, DecodeError> {
        let kind = *self
            .take(1)
            .and_then(|b| b.first())
            .ok_or(DecodeError::Truncated)?;
        match kind {
            0 => Ok(Section::Body(self.document()?)),
            1 => {
                let size = self
                    .i32()
                    .and_then(|s| usize::try_from(s).ok())
                    .ok_or(DecodeError::Truncated)?;
                let end = (self.pos + size).saturating_sub(4);
                let rest = self
                    .bytes
                    .get(self.pos..end)
                    .ok_or(DecodeError::Truncated)?;
                let nul = rest
                    .iter()
                    .position(|b| *b == 0)
                    .ok_or(DecodeError::Truncated)?;
                let identifier =
                    String::from_utf8_lossy(rest.get(..nul).unwrap_or_default()).into_owned();
                self.pos += nul + 1;
                let mut documents = Vec::new();
                while self.pos < end {
                    documents.push(self.document()?);
                }
                Ok(Section::Sequence {
                    identifier,
                    documents,
                })
            }
            other => Err(DecodeError::SectionKind(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_the_ping_frame_of_the_transport_scenarios() {
        let frame = encode(&doc! { "ping": 1 }, 42).unwrap();
        assert_eq!(
            hex::encode(frame),
            "240000002a00000000000000dd07000000000000000f0000001070696e67000100000000"
        );
    }

    #[test]
    fn decodes_body_and_sequence_sections() {
        let bytes = hex::decode("3f0000002a00000000000000dd07000000000000000f0000001070696e67000100000000011a000000646f63756d656e7473000c0000001061000100000000").unwrap();
        let frame = Frame::decode(&bytes).unwrap();
        assert_eq!(frame.body(), Some(&doc! { "ping": 1 }));
        assert_eq!(
            frame.sections.get(1),
            Some(&Section::Sequence {
                identifier: "documents".to_owned(),
                documents: vec![doc! { "a": 1 }]
            })
        );
    }
}
