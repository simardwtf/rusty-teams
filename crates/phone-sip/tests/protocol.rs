use phone_core::{CountryCode, Dialable, Secret, is_emergency};
use phone_sip::{
    AccountLine, CallId, Command, DtmfDigits, EncodeError, NetstringDecoder, SipEvent,
    decode_event, encode_command, encode_dial,
};
use serde_json::{Value, json};

fn sent(cmd: &Command, token: u64) -> Value {
    let bytes = encode_command(cmd, token, None).unwrap();
    let mut out = NetstringDecoder::new().push(&bytes);
    assert_eq!(out.len(), 1);
    out.remove(0).unwrap()
}

fn id() -> CallId {
    CallId::new("e45eb6a17493035d").unwrap()
}

#[test]
fn commands_use_the_measured_names() {
    let d = Dialable::new("+1 438 555 0100", CountryCode(1)).unwrap();
    assert_eq!(
        sent(&Command::Dial(d), 1),
        json!({"command":"dial","params":"14385550100","token":"1"})
    );
    for (cmd, name) in [
        (Command::Accept { call: id() }, "accept"),
        (Command::Hangup { call: id() }, "hangup"),
        (Command::Hold { call: id() }, "hold"),
        (Command::Resume { call: id() }, "resume"),
    ] {
        // baresip 1.1.0 resolves the call id given as params.
        assert_eq!(
            sent(&cmd, 2),
            json!({"command":name,"params":"e45eb6a17493035d","token":"2"})
        );
    }
    assert_eq!(
        sent(&Command::Mute(true), 3),
        json!({"command":"mute","token":"3"})
    );
    assert_eq!(
        sent(&Command::Mute(false), 3),
        json!({"command":"mute","token":"3"})
    );
    assert_eq!(
        sent(
            &Command::Dtmf {
                call: id(),
                digits: DtmfDigits::new("23#*").unwrap()
            },
            4
        ),
        json!({"command":"sndcode","params":"23#*","token":"4"})
    );
}

/// Two live calls: `current` is baresip's current call, and the command addresses the other one.
/// baresip 1.1.0 uses the first parameter as the call id (`uag_call_find`); a URI does not match.
#[test]
fn call_commands_address_the_other_call_by_bare_id() {
    let current = CallId::new("aaaaaaaaaaaaaaaa").unwrap();
    let other = CallId::new("bbbbbbbbbbbbbbbb").unwrap();
    assert_ne!(current.as_str(), other.as_str());
    for (cmd, name) in [
        (
            Command::Accept {
                call: other.clone(),
            },
            "accept",
        ),
        (
            Command::Hangup {
                call: other.clone(),
            },
            "hangup",
        ),
        (
            Command::Hold {
                call: other.clone(),
            },
            "hold",
        ),
        (
            Command::Resume {
                call: other.clone(),
            },
            "resume",
        ),
    ] {
        let v = sent(&cmd, 9);
        let params = v["params"].as_str().expect(name);
        // ctrl_tcp joins `command` and `params` with one space. The first parameter is that string.
        let line = format!("{} {}", v["command"].as_str().unwrap(), params);
        let first = line.split_once(' ').unwrap().1;
        assert_eq!(v["command"], name);
        assert_eq!(first, other.as_str(), "{name} while {current} is current");
        assert!(!first.contains(':'), "{name} sent a URI: {first}");
        assert!(!first.contains("transport"), "{name}");
    }
}

#[test]
fn tokens_are_json_strings_of_the_u64() {
    let v = sent(&Command::Mute(true), u64::MAX);
    assert_eq!(v["token"], json!("18446744073709551615"));
}

#[test]
fn uanew_renders_the_account_with_the_secret() {
    let line = AccountLine::new("owner", "montreal1.voip.ms").unwrap();
    let secret = Secret::new("s3cret".into());
    let bytes = encode_command(&Command::UaNew(line.clone()), 5, Some(&secret)).unwrap();
    let v = NetstringDecoder::new().push(&bytes).remove(0).unwrap();
    assert_eq!(v["command"], "uanew");
    assert_eq!(
        v["params"],
        "<sip:owner@montreal1.voip.ms;transport=tls>;mediaenc=srtp-mand;auth_pass=\"s3cret\""
    );
    let no_secret = sent(&Command::UaNew(line), 6);
    assert!(!no_secret["params"].as_str().unwrap().contains("auth_pass"));
    assert!(
        !encode_command(
            &Command::UaNew(AccountLine::new("a", "h").unwrap()),
            1,
            Some(&Secret::new("x\"y".into()))
        )
        .unwrap_err()
        .to_string()
        .contains("x\"y")
    );
}

#[test]
fn emergency_numbers_cannot_reach_the_encoder() {
    for s in [
        "911",
        "9-1-1",
        "+1 911",
        "1911",
        "*67911",
        "tel:911",
        "sip:911@host;transport=tls",
        "９１１",
        "+44 999",
        "112",
    ] {
        assert!(Dialable::new(s, CountryCode(1)).is_err(), "{s}");
        assert!(is_emergency(s), "{s}");
    }
}

#[test]
fn call_id_and_dtmf_validation() {
    assert!(CallId::new("").is_err());
    assert!(CallId::new("a b").is_err());
    assert!(CallId::new("x\n").is_err());
    assert!(CallId::new("é").is_err());
    assert!(CallId::new(&"a".repeat(513)).is_err());
    assert!(CallId::new("0123456789abcdef0123456789abcdef@192.0.2.10:5061").is_ok());
    assert!(CallId::new(&"a".repeat(512)).is_ok());
    assert!(DtmfDigits::new("").is_err());
    assert!(DtmfDigits::new("12;").is_err());
    assert!(DtmfDigits::new("1\n").is_err());
    assert!(DtmfDigits::new(&"1".repeat(33)).is_err());
    assert!(DtmfDigits::new("0123456789*#").is_ok());
}

fn fixture(name: &str) -> Vec<Value> {
    let bytes = std::fs::read(format!("tests/fixtures/{name}")).unwrap();
    NetstringDecoder::new()
        .push(&bytes)
        .into_iter()
        .map(Result::unwrap)
        .collect()
}

fn events(name: &str) -> Vec<SipEvent> {
    fixture(name).iter().filter_map(decode_event).collect()
}

#[test]
fn registration_fixtures() {
    let ev = events("register.ns");
    assert!(ev.contains(&SipEvent::Registered {
        aor: "sip:alice@127.0.0.1:25060".into()
    }));
    assert!(ev.contains(&SipEvent::RegistrationFailed {
        aor: "sip:mallory@127.0.0.1:25060".into(),
        reason: "403 Forbidden".into()
    }));
    // REGISTERING / UNREGISTERING are not events we model.
    assert!(!ev.iter().any(|e| matches!(e, SipEvent::Closed { .. })));
}

#[test]
fn caller_call_fixture() {
    let ev = events("call-caller.ns");
    let call = CallId::new("e45eb6a17493035d").unwrap();
    assert!(ev.contains(&SipEvent::Ringing { call: call.clone() }));
    assert!(ev.contains(&SipEvent::Established { call: call.clone() }));
    assert!(
        ev.iter()
            .any(|e| matches!(e, SipEvent::Held { call: c } if *c == call))
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, SipEvent::Resumed { call: c } if *c == call))
    );
    assert!(ev.iter().any(|e| matches!(e, SipEvent::Closed { call: c, reason } if *c == call && reason == "Connection reset by user")));
    // Noise never surfaces.
    let raw = fixture("call-caller.ns");
    for v in raw.iter().filter(|v| {
        matches!(
            v["type"].as_str(),
            Some("CALL_RTCP" | "CALL_LOCAL_SDP" | "CALL_ANSWERED" | "CALL_RTPESTAB")
        )
    }) {
        assert_eq!(decode_event(v), None, "{v}");
    }
}

#[test]
fn callee_fixture() {
    let ev = events("call-callee.ns");
    assert!(
        ev.iter().any(
            |e| matches!(e, SipEvent::Incoming { peer, .. } if peer == "sip:a@127.0.0.1:25061")
        )
    );
    let digits: Vec<char> = ev
        .iter()
        .filter_map(|e| match e {
            SipEvent::Dtmf { digit, .. } => Some(*digit),
            _ => None,
        })
        .collect();
    assert_eq!(digits.len(), 4);
    assert!(
        digits
            .iter()
            .all(|c| c.is_ascii_digit() || *c == '#' || *c == '*')
    );
    assert!(ev.iter().any(|e| matches!(e, SipEvent::Closed { .. })));
}

#[test]
fn reject_fixture_keeps_free_text_reasons() {
    let ev = events("reject-quit.ns");
    assert!(ev.iter().any(
        |e| matches!(e, SipEvent::Closed { reason, .. } if reason == "Connection reset by user")
    ));
    // SHUTDOWN / EXIT are not modelled.
    assert_eq!(
        fixture("reject-quit.ns")
            .iter()
            .filter(|v| v["type"] == "EXIT")
            .map(decode_event)
            .collect::<Vec<_>>(),
        vec![None]
    );
}

#[test]
fn responses_decode_by_token_and_hide_data_in_debug() {
    let v = json!({"response":true,"ok":false,"data":"Invalid argument","token":"42"});
    let e = decode_event(&v).unwrap();
    assert_eq!(
        e,
        SipEvent::Response {
            token: 42,
            ok: false,
            data: "Invalid argument".into()
        }
    );
    let v = json!({"response":true,"ok":true,"data":"Creating UA for ...;auth_pass=\"zzz\"","token":"7"});
    assert!(!format!("{:?}", decode_event(&v).unwrap()).contains("zzz"));
    // A token that is not our u64 is not ours.
    assert_eq!(
        decode_event(&json!({"response":true,"ok":true,"data":"","token":"abc"})),
        None
    );
    assert_eq!(
        decode_event(&json!({"response":true,"ok":true,"data":"","token":7})),
        None
    );
}

#[test]
fn remote_sdp_direction_maps_to_held_and_resumed() {
    let base = |dir: &str| json!({"event":true,"type":"CALL_REMOTE_SDP","class":"other","id":"abc123","remoteaudiodir":dir,"param":"offer"});
    let call = CallId::new("abc123").unwrap();
    assert_eq!(
        decode_event(&base("sendonly")),
        Some(SipEvent::Held { call: call.clone() })
    );
    assert_eq!(
        decode_event(&base("inactive")),
        Some(SipEvent::Held { call: call.clone() })
    );
    assert_eq!(
        decode_event(&base("sendrecv")),
        Some(SipEvent::Resumed { call })
    );
}

#[test]
fn unknown_or_malformed_is_none() {
    assert_eq!(
        decode_event(&json!({"event":true,"type":"SOMETHING_NEW","class":"other"})),
        None
    );
    assert_eq!(
        decode_event(&json!({"event":true,"type":"CALL_RINGING"})),
        None
    ); // no id
    assert_eq!(
        decode_event(&json!({"event":true,"type":"CALL_RINGING","id":"bad id"})),
        None
    );
    assert_eq!(
        decode_event(&json!({"event":true,"type":"CALL_DTMF_START","id":"a","param":""})),
        None
    );
    assert_eq!(decode_event(&json!({"type":"REGISTER_OK"})), None);
    assert_eq!(decode_event(&json!([1, 2])), None);
    assert_eq!(decode_event(&json!(null)), None);
}

#[test]
fn dial_encoder_refuses_emergency_numbers_on_its_own() {
    for n in ["911", "+1911", "+44999", "112", "sip:911@h", "9-1-1"] {
        assert_eq!(encode_dial(n, 1), Err(EncodeError::Emergency), "{n}");
    }
    let bytes = encode_dial("+14385550199", 1).unwrap();
    let v = NetstringDecoder::new().push(&bytes).remove(0).unwrap();
    assert_eq!(
        v,
        json!({"command":"dial","params":"+14385550199","token":"1"})
    );
}

#[test]
fn dialled_numbers_take_the_form_voipms_routes() {
    for (typed, dialled) in [
        ("+1 514 555 0100", "15145550100"),
        ("514 555 0100", "15145550100"),
        ("+44 20 7946 0000", "011442079460000"),
        ("011 44 20 7946 0000", "011442079460000"),
        ("+1 911 555 0100", "19115550100"),
    ] {
        let d = Dialable::new(typed, CountryCode(1)).unwrap();
        assert_eq!(
            sent(&Command::Dial(d), 1)["params"],
            json!(dialled),
            "{typed}"
        );
    }
}

#[test]
fn number_merely_containing_911_still_dials() {
    let d = Dialable::new("+1 911 555 0100", CountryCode(1));
    if let Ok(d) = d {
        assert!(encode_command(&Command::Dial(d), 1, None).is_ok());
    } else {
        panic!("+1 911 555 0100 should be dialable");
    }
}

#[test]
fn dtmf_event_with_invalid_digit_is_ignored() {
    let ev = |p: &str| json!({"event":true,"type":"CALL_DTMF_START","id":"a","param":p});
    for ok in ["0", "9", "*", "#", "A", "D"] {
        assert!(decode_event(&ev(ok)).is_some(), "{ok}");
    }
    for bad in ["x", "E", "\n", " ", "é"] {
        assert_eq!(decode_event(&ev(bad)), None, "{bad:?}");
    }
}

const PROVIDER_ID: &str = "0123456789abcdef0123456789abcdef@192.0.2.10:5061";

#[test]
fn an_incoming_call_with_a_providers_call_id_is_decoded() {
    let call = CallId::new(PROVIDER_ID).unwrap();
    let incoming = json!({"event":true,"type":"CALL_INCOMING","class":"call",
        "accountaor":"sip:100000_demo@example.com","direction":"incoming",
        "peeruri":"sip:14385550101@example.com","id":PROVIDER_ID,"param":"sip:14385550101@example.com"});
    assert_eq!(
        decode_event(&incoming),
        Some(SipEvent::Incoming {
            call: call.clone(),
            peer: "sip:14385550101@example.com".into()
        })
    );
    let closed = json!({"event":true,"type":"CALL_CLOSED","class":"call","id":PROVIDER_ID,
        "param":"Connection reset by peer"});
    assert_eq!(
        decode_event(&closed),
        Some(SipEvent::Closed {
            call,
            reason: "Connection reset by peer".into()
        })
    );
}

#[test]
fn commands_carry_a_providers_call_id_whole() {
    for (cmd, name) in [
        (
            Command::Accept {
                call: CallId::new(PROVIDER_ID).unwrap(),
            },
            "accept",
        ),
        (
            Command::Hangup {
                call: CallId::new(PROVIDER_ID).unwrap(),
            },
            "hangup",
        ),
        (
            Command::Hold {
                call: CallId::new(PROVIDER_ID).unwrap(),
            },
            "hold",
        ),
        (
            Command::Resume {
                call: CallId::new(PROVIDER_ID).unwrap(),
            },
            "resume",
        ),
    ] {
        assert_eq!(
            sent(&cmd, 2),
            json!({"command":name,"params":PROVIDER_ID,"token":"2"})
        );
    }
}
