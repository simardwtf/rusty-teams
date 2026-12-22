use base64::{Engine, engine::general_purpose::STANDARD};
use omp::frame::{FrameDecoder, FrameError, MAX_REASSEMBLED_BYTES};
use serde_json::{Value, json};

fn chunk(id: &str, index: usize, count: usize, byte_length: usize, data: &[u8]) -> Vec<u8> {
    json!({"type":"rpc_chunk","chunkId":id,"index":index,"count":count,
           "byteLength":byte_length,"data":STANDARD.encode(data)})
    .to_string()
    .into_bytes()
}

fn sample() -> (Value, Vec<u8>) {
    let v = json!({"type":"response","id":"1","payload":"x".repeat(3072)});
    let bytes = serde_json::to_vec(&v).unwrap();
    (v, bytes)
}

#[test]
fn plain_object_passes_through() {
    let mut d = FrameDecoder::new();
    let v = d.push_line(br#"{"type":"response","id":"1"}"#).unwrap();
    assert_eq!(v, Some(json!({"type":"response","id":"1"})));
}

#[test]
fn blank_line_is_none() {
    let mut d = FrameDecoder::new();
    assert_eq!(d.push_line(b"").unwrap(), None);
    assert_eq!(d.push_line(b"  \r").unwrap(), None);
}

#[test]
fn unknown_type_is_returned_untouched() {
    let mut d = FrameDecoder::new();
    let v = d
        .push_line(br#"{"type":"future_thing","a":[1,2]}"#)
        .unwrap();
    assert_eq!(v, Some(json!({"type":"future_thing","a":[1,2]})));
}

#[test]
fn three_chunks_reassemble_to_original() {
    let (v, bytes) = sample();
    let n = bytes.len();
    let third = n / 3;
    let mut d = FrameDecoder::new();
    assert_eq!(
        d.push_line(&chunk("rpc-1", 0, 3, n, &bytes[..third]))
            .unwrap(),
        None
    );
    assert_eq!(
        d.push_line(&chunk("rpc-1", 1, 3, n, &bytes[third..2 * third]))
            .unwrap(),
        None
    );
    let out = d
        .push_line(&chunk("rpc-1", 2, 3, n, &bytes[2 * third..]))
        .unwrap();
    assert_eq!(out, Some(v));
}

#[test]
fn interleaved_chunk_id_is_rejected() {
    let (_, bytes) = sample();
    let n = bytes.len();
    let mut d = FrameDecoder::new();
    d.push_line(&chunk("rpc-1", 0, 2, n, &bytes[..10])).unwrap();
    let err = d
        .push_line(&chunk("rpc-2", 1, 2, n, &bytes[10..]))
        .unwrap_err();
    assert!(matches!(err, FrameError::ChunkInterleaved));
}

#[test]
fn non_chunk_frame_inside_sequence_is_rejected() {
    let (_, bytes) = sample();
    let mut d = FrameDecoder::new();
    d.push_line(&chunk("rpc-1", 0, 2, bytes.len(), &bytes[..10]))
        .unwrap();
    let err = d.push_line(br#"{"type":"response"}"#).unwrap_err();
    assert!(matches!(err, FrameError::ChunkInterleaved));
}

#[test]
fn out_of_order_index_is_rejected() {
    let (_, bytes) = sample();
    let n = bytes.len();
    let mut d = FrameDecoder::new();
    d.push_line(&chunk("rpc-1", 0, 3, n, &bytes[..10])).unwrap();
    let err = d
        .push_line(&chunk("rpc-1", 2, 3, n, &bytes[10..]))
        .unwrap_err();
    assert!(matches!(err, FrameError::ChunkOutOfOrder));
}

#[test]
fn first_chunk_must_have_index_zero() {
    let mut d = FrameDecoder::new();
    let err = d.push_line(&chunk("rpc-1", 1, 3, 10, b"abc")).unwrap_err();
    assert!(matches!(err, FrameError::ChunkOutOfOrder));
}

#[test]
fn byte_length_mismatch_is_rejected() {
    let (_, bytes) = sample();
    let mut d = FrameDecoder::new();
    d.push_line(&chunk("rpc-1", 0, 2, bytes.len() + 5, &bytes[..10]))
        .unwrap();
    let err = d
        .push_line(&chunk("rpc-1", 1, 2, bytes.len() + 5, &bytes[10..]))
        .unwrap_err();
    assert!(matches!(err, FrameError::ChunkLength));
}

#[test]
fn declared_length_over_cap_is_rejected_before_buffering() {
    let mut d = FrameDecoder::new();
    let err = d
        .push_line(&chunk("rpc-1", 0, 2, MAX_REASSEMBLED_BYTES + 1, b"abc"))
        .unwrap_err();
    assert!(matches!(err, FrameError::TooLarge));
}

#[test]
fn invalid_utf8_after_reassembly_is_rejected() {
    let bytes = [b'{', 0xff, 0xfe, b'}'];
    let mut d = FrameDecoder::new();
    let err = d.push_line(&chunk("rpc-1", 0, 1, 4, &bytes)).unwrap_err();
    assert!(matches!(err, FrameError::InvalidUtf8));
}

#[test]
fn bad_base64_and_bad_json_are_errors() {
    let mut d = FrameDecoder::new();
    let line =
        br#"{"type":"rpc_chunk","chunkId":"a","index":0,"count":1,"byteLength":3,"data":"!!!"}"#;
    assert!(matches!(d.push_line(line).unwrap_err(), FrameError::Base64));
    assert!(matches!(
        d.push_line(b"{nope").unwrap_err(),
        FrameError::Json(_)
    ));
}

#[test]
fn reassembled_non_object_is_rejected() {
    let mut d = FrameDecoder::new();
    let err = d.push_line(&chunk("rpc-1", 0, 1, 3, b"[1]")).unwrap_err();
    assert!(matches!(err, FrameError::Json(_)));
}

#[test]
fn decoder_recovers_after_an_error() {
    let (_, bytes) = sample();
    let mut d = FrameDecoder::new();
    d.push_line(&chunk("rpc-1", 0, 3, bytes.len(), &bytes[..10]))
        .unwrap();
    assert!(
        d.push_line(&chunk("rpc-9", 1, 3, bytes.len(), b"x"))
            .is_err()
    );
    let v = d.push_line(br#"{"type":"response","id":"2"}"#).unwrap();
    assert_eq!(v, Some(json!({"type":"response","id":"2"})));
}
