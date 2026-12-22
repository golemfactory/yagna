//! GSB frames on the link's QUIC streams, as yagna's hybrid net writes
//! them: a big-endian length and a protobuf `Packet`. The ExeUnit's endpoint
//! ([`crate::exeunit`]) takes the same `CallRequest` frames as the
//! provider's yagna and answers with the same `CallReply` frames, so a
//! requestor can send one request buffer to either.

use prost::Message;

use ya_sb_proto::codec::{GsbMessage, ProtocolError};
use ya_sb_proto::{CallReply, CallReplyCode, CallReplyType, CallRequest};
use ya_service_bus::{Error, ResponseChunk};

/// One reply chunk of a GSB call, or the call's error.
pub type Reply = Result<ResponseChunk, Error>;

pub fn encode_message(msg: GsbMessage) -> Result<Vec<u8>, Error> {
    let packet = ya_sb_proto::Packet { packet: Some(msg) };
    let len: usize = packet.encoded_len();

    let mut dst = Vec::with_capacity(4 + len);
    dst.extend((len as u32).to_be_bytes());
    packet
        .encode(&mut dst)
        .map_err(|e| Error::EncodingProblem(e.to_string()))?;

    Ok(dst)
}

/// Decodes a frame with its length prefix. `None` if `src` is shorter than
/// the frame.
pub fn decode_message(src: &[u8]) -> Result<Option<GsbMessage>, Error> {
    let msg_length = match src.get(..4) {
        Some(prefix) => u32::from_be_bytes(prefix.try_into().expect("4 bytes")) as usize,
        None => return Ok(None),
    };
    if src.len() < 4 + msg_length {
        return Ok(None);
    }

    let packet = ya_sb_proto::Packet::decode(&src[4..4 + msg_length])
        .map_err(|e| Error::EncodingProblem(e.to_string()))?;
    match packet.packet {
        Some(msg) => Ok(Some(msg)),
        None => Err(Error::EncodingProblem(
            ProtocolError::UnrecognizedMessageType.to_string(),
        )),
    }
}

pub fn encode_request(
    caller: impl ToString,
    address: String,
    request_id: String,
    data: Vec<u8>,
    no_reply: bool,
) -> Result<Vec<u8>, Error> {
    encode_message(GsbMessage::CallRequest(CallRequest {
        caller: caller.to_string(),
        address,
        request_id,
        data,
        no_reply,
    }))
}

pub fn reply_ok(request_id: impl ToString, chunk: ResponseChunk) -> GsbMessage {
    let reply_type = if chunk.is_full() {
        CallReplyType::Full
    } else {
        CallReplyType::Partial
    };
    GsbMessage::CallReply(CallReply {
        request_id: request_id.to_string(),
        code: CallReplyCode::CallReplyOk as i32,
        reply_type: reply_type as i32,
        data: chunk.into_bytes(),
    })
}

/// As yagna's net answers every error: a bad request with the error's text,
/// which callers match on.
pub fn reply_err(request_id: impl ToString, err: impl ToString) -> GsbMessage {
    GsbMessage::CallReply(CallReply {
        request_id: request_id.to_string(),
        code: CallReplyCode::CallReplyBadRequest as i32,
        reply_type: CallReplyType::Full as i32,
        data: err.to_string().into_bytes(),
    })
}

pub fn reply_eos(request_id: impl ToString) -> GsbMessage {
    reply_ok(request_id, ResponseChunk::Full(Vec::new()))
}

/// A reply frame as the GSB reply it stands for, and whether it ends the
/// call.
pub fn reply_item(reply: CallReply) -> (Reply, bool) {
    let full = reply.reply_type != CallReplyType::Partial as i32;
    if reply.code == CallReplyCode::CallReplyOk as i32 {
        let chunk = if full {
            ResponseChunk::Full(reply.data)
        } else {
            ResponseChunk::Part(reply.data)
        };
        return (Ok(chunk), full);
    }
    let message = String::from_utf8_lossy(&reply.data).to_string();
    if reply.code == CallReplyCode::ServiceFailure as i32 {
        (Err(Error::GsbFailure(message)), true)
    } else {
        (Err(Error::GsbBadRequest(message)), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        let frame = encode_request(
            "0x95369fc6fd02afeca110b9c32a21fb8ad899ee0a",
            "/net/0x95369fc6fd02afeca110b9c32a21fb8ad899ee0a/exeunit/a/Exec".into(),
            "7".into(),
            vec![1, 2, 3],
            false,
        )
        .unwrap();
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            frame.len() - 4
        );
        match decode_message(&frame).unwrap() {
            Some(GsbMessage::CallRequest(r)) => {
                assert_eq!(r.caller, "0x95369fc6fd02afeca110b9c32a21fb8ad899ee0a");
                assert!(r.address.ends_with("/exeunit/a/Exec"));
                assert_eq!(r.request_id, "7");
                assert_eq!(r.data, vec![1, 2, 3]);
                assert!(!r.no_reply);
            }
            other => panic!("{other:?}"),
        }
        // A frame that is not complete yet.
        assert!(decode_message(&frame[..frame.len() - 1]).unwrap().is_none());
        assert!(decode_message(&frame[..3]).unwrap().is_none());
    }

    #[test]
    fn replies_round_trip() {
        let reply = |msg: GsbMessage| match decode_message(&encode_message(msg).unwrap()) {
            Ok(Some(GsbMessage::CallReply(r))) => reply_item(r),
            other => panic!("{other:?}"),
        };
        let (item, last) = reply(reply_ok("1", ResponseChunk::Part(vec![1])));
        assert!(matches!(item, Ok(ResponseChunk::Part(d)) if d == vec![1]));
        assert!(!last);
        let (item, last) = reply(reply_ok("1", ResponseChunk::Full(vec![2])));
        assert!(matches!(item, Ok(ResponseChunk::Full(d)) if d == vec![2]));
        assert!(last);
        let (item, last) = reply(reply_eos("1"));
        assert!(matches!(item, Ok(ResponseChunk::Full(d)) if d.is_empty()));
        assert!(last);
        let (item, last) = reply(reply_err("1", "no endpoint"));
        assert!(matches!(item, Err(Error::GsbBadRequest(m)) if m == "no endpoint"));
        assert!(last);
        let failure = GsbMessage::CallReply(CallReply {
            request_id: "1".into(),
            code: CallReplyCode::ServiceFailure as i32,
            reply_type: CallReplyType::Full as i32,
            data: b"down".to_vec(),
        });
        let (item, last) = reply(failure);
        assert!(matches!(item, Err(Error::GsbFailure(m)) if m == "down"));
        assert!(last);
    }
}
