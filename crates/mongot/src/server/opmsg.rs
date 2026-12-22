//! OP_MSG framing as `MessageMarshaller` and `MessageMessage` read and write it.

use bson::RawDocumentBuf;
use bytes::{BufMut, Bytes, BytesMut};

const HEADER_LEN: usize = 16;
const OP_MSG: i32 = 2013;
/// `MessageMessage.forResponse` hard-codes the request id of every reply.
const REPLY_REQUEST_ID: i32 = 17;

/// A decoded request frame.
#[derive(Debug)]
pub struct Frame {
    pub request_id: i32,
    /// Sections in frame order: `Some(document)` for kind 0, `None` for a kind 1 sequence.
    pub sections: Vec<Option<RawDocumentBuf>>,
}

/// The frame cannot be decoded, which fails the gRPC call.
#[derive(Debug, thiserror::Error)]
#[error("cannot decode OP_MSG")]
pub struct DecodeError;

fn int_at(bytes: &[u8], at: usize) -> Result<i32, DecodeError> {
    let four = bytes.get(at..at.wrapping_add(4)).ok_or(DecodeError)?;
    Ok(i32::from_le_bytes(four.try_into().map_err(|_e| DecodeError)?))
}

fn document(bytes: &[u8]) -> Result<(RawDocumentBuf, usize), DecodeError> {
    let len = usize::try_from(int_at(bytes, 0)?).map_err(|_e| DecodeError)?;
    let doc = bytes.get(..len).ok_or(DecodeError)?;
    Ok((RawDocumentBuf::from_bytes(doc.to_vec()).map_err(|_e| DecodeError)?, len))
}

/// Decodes a frame. A wrong `messageLength` is tolerated as the Java reader tolerates it: the
/// body is the declared length or what is there, whichever is shorter.
pub fn decode(bytes: &[u8]) -> Result<Frame, DecodeError> {
    let declared = usize::try_from(int_at(bytes, 0)?).map_err(|_e| DecodeError)?;
    let request_id = int_at(bytes, 4)?;
    if int_at(bytes, 12)? != OP_MSG || declared < HEADER_LEN {
        return Err(DecodeError);
    }
    let body = bytes.get(HEADER_LEN..declared.min(bytes.len())).ok_or(DecodeError)?;
    int_at(body, 0)?;
    let mut rest = body.get(4..).ok_or(DecodeError)?;
    let mut sections = Vec::new();
    // MessageMessage stops when fewer than 5 bytes remain, which also skips a checksum.
    while rest.len() >= 5 {
        let (kind, payload) = rest.split_first().ok_or(DecodeError)?;
        let consumed = match kind {
            0 => {
                let (doc, len) = document(payload)?;
                sections.push(Some(doc));
                len
            }
            1 => {
                let len = usize::try_from(int_at(payload, 0)?).map_err(|_e| DecodeError)?;
                payload.get(..len).ok_or(DecodeError)?;
                sections.push(None);
                len
            }
            _ => return Err(DecodeError),
        };
        rest = payload.get(consumed..).ok_or(DecodeError)?;
    }
    Ok(Frame { request_id, sections })
}

/// Encodes a reply with one body section.
pub fn encode(response_to: i32, body: &[u8]) -> Bytes {
    let len = HEADER_LEN + 4 + 1 + body.len();
    let mut out = BytesMut::with_capacity(len);
    out.put_i32_le(i32::try_from(len).unwrap_or(i32::MAX));
    out.put_i32_le(REPLY_REQUEST_ID);
    out.put_i32_le(response_to);
    out.put_i32_le(OP_MSG);
    out.put_u32_le(0);
    out.put_u8(0);
    out.put_slice(body);
    out.freeze()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn decodes_a_ping_frame() {
        let frame = decode(&hex("240000002a00000000000000dd07000000000000000f0000001070696e67000100000000")).unwrap();
        assert_eq!(frame.request_id, 42);
        assert_eq!(frame.sections.len(), 1);
    }

    #[rstest::rstest]
    #[case::other_opcode("240000002a00000000000000d407000000000000000f0000001070696e67000100000000")]
    #[case::short_header("240000002a0000000000")]
    #[case::length_below_header("0f0000002a00000000000000dd07000000000000000f0000001070696e67000100000000")]
    #[case::no_flag_bits("120000002a00000000000000dd0700000000")]
    #[case::unknown_kind("240000002a00000000000000dd07000000000000020f0000001070696e67000100000000")]
    #[case::bson_past_end("240000002a00000000000000dd0700000000000000e80300001070696e67000100000000")]
    fn rejects_malformed_frames(#[case] frame: &str) {
        assert!(decode(&hex(frame)).is_err());
    }

    #[rstest::rstest]
    #[case::checksum_trailer("280000002a00000000000000dd07000001000000000f0000001070696e67000100000000deadbeef", 1)]
    #[case::trailing_bytes("270000002a00000000000000dd07000000000000000f0000001070696e67000100000000010203", 1)]
    #[case::length_too_long("c80000002a00000000000000dd07000000000000000f0000001070696e67000100000000", 1)]
    #[case::length_cuts_sections("140000002a00000000000000dd07000000000000000f0000001070696e67000100000000", 0)]
    fn tolerates_odd_frames(#[case] frame: &str, #[case] sections: usize) {
        assert_eq!(decode(&hex(frame)).unwrap().sections.len(), sections);
    }

    #[test]
    fn encodes_the_reply_header() {
        let reply = encode(42, &hex("0c000000106f6b000100000000"));
        assert_eq!(&reply[..16], &hex("22000000110000002a000000dd070000")[..]);
    }
}
