use phone_sip::{NETSTRING_MAX_BYTES, NetstringDecoder, NetstringError, encode};
use serde_json::{Value, json};

fn ns(payload: &str) -> Vec<u8> {
    format!("{}:{},", payload.len(), payload).into_bytes()
}

fn all(bytes: &[u8]) -> Vec<Result<Value, NetstringError>> {
    NetstringDecoder::new().push(bytes)
}

#[test]
fn fixtures_decode() {
    for (name, count) in [
        ("call-caller.ns", 26),
        ("call-callee.ns", 23),
        ("register.ns", 12),
        ("reject-quit.ns", 10),
    ] {
        let bytes = std::fs::read(format!("tests/fixtures/{name}")).unwrap();
        let out = all(&bytes);
        assert_eq!(out.len(), count, "{name}");
        assert!(out.iter().all(Result::is_ok), "{name}");
    }
}

#[test]
fn split_at_every_byte_boundary_decodes_the_same() {
    let bytes = std::fs::read("tests/fixtures/call-callee.ns").unwrap();
    let whole: Vec<Value> = all(&bytes).into_iter().map(Result::unwrap).collect();
    for cut in 0..=bytes.len() {
        let mut d = NetstringDecoder::new();
        let mut got = d.push(&bytes[..cut]);
        got.extend(d.push(&bytes[cut..]));
        let got: Vec<Value> = got.into_iter().map(Result::unwrap).collect();
        assert_eq!(got, whole, "cut at {cut}");
    }
    let mut d = NetstringDecoder::new();
    let mut got = Vec::new();
    for b in &bytes {
        got.extend(d.push(std::slice::from_ref(b)));
    }
    assert_eq!(
        got.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
        whole
    );
}

#[test]
fn encode_round_trips() {
    let v = json!({"command":"hold","params":"é\n\"","token":"7"});
    let bytes = encode(&v);
    assert_eq!(all(&bytes), vec![Ok(v)]);
}

#[test]
fn oversize_is_detected_from_the_prefix() {
    assert_eq!(NETSTRING_MAX_BYTES, 65_536);
    let mut d = NetstringDecoder::new();
    // Only the prefix is sent: no payload was needed to reject it.
    assert_eq!(d.push(b"65537:"), vec![Err(NetstringError::Oversize)]);
    assert!(d.is_poisoned());
    // Exactly at the limit is accepted.
    let payload = format!("\"{}\"", "a".repeat(NETSTRING_MAX_BYTES - 2));
    let out = all(&ns(&payload));
    assert!(out[0].is_ok());
}

#[test]
fn bad_lengths() {
    for input in [
        &b"12x:"[..],
        b":{},",
        b"-1:{},",
        b"01:{},",
        b"00:,",
        b"123456:",
        b"999999999999999999999:",
        b" 2:{},",
    ] {
        assert_eq!(
            all(input),
            vec![Err(NetstringError::BadLength)],
            "{:?}",
            String::from_utf8_lossy(input)
        );
    }
}

#[test]
fn missing_comma() {
    assert_eq!(all(b"2:{}x"), vec![Err(NetstringError::MissingComma)]);
}

#[test]
fn garbage_json() {
    assert_eq!(all(&ns("{nope")), vec![Err(NetstringError::Json)]);
    assert_eq!(all(b"0:,"), vec![Err(NetstringError::Json)]);
}

#[test]
fn poisoned_after_any_error_and_frames_before_it_survive() {
    let mut input = ns("{\"a\":1}");
    input.extend_from_slice(b"1:x,");
    input.extend_from_slice(&ns("{\"b\":2}"));
    let mut d = NetstringDecoder::new();
    let out = d.push(&input);
    assert_eq!(out, vec![Ok(json!({"a":1})), Err(NetstringError::Json)]);
    assert!(d.is_poisoned());
    assert!(d.push(&ns("{}")).is_empty());
}

#[test]
fn several_frames_in_one_push() {
    let mut input = ns("{\"a\":1}");
    input.extend_from_slice(&ns("[1,2]"));
    assert_eq!(all(&input), vec![Ok(json!({"a":1})), Ok(json!([1, 2]))]);
}
