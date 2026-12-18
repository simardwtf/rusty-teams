use phone_core::{CountryCode, DialError, Dialable, is_emergency};

const TABLE: &[(&str, bool)] = &[
    ("911", true),
    ("9-1-1", true),
    ("9 1 1", true),
    ("+1 911", true),
    ("1911", true),
    ("+1-911", true),
    ("*67911", true),
    ("*82 911", true),
    ("tel:911", true),
    ("tel:+1911", true),
    ("sip:911@london1.voip.ms", true),
    ("sips:911@h;transport=tls", true),
    ("(911)", true),
    ("112", true),
    ("+44 999", true),
    ("+33 112", true),
    ("+61 000", true),
    ("933", true),
    ("988", true),
    ("９１１", true),
    ("911\u{200b}", true),
    ("19110", true),
    ("+1 438 555 0199", false),
    ("4385550142", false),
    ("+1 911 555 0100", false),
    ("+1 438 555 0911", false),
];

#[test]
fn emergency_table() {
    for (input, expected) in TABLE {
        assert_eq!(is_emergency(input), *expected, "is_emergency({input:?})");
    }
}

#[test]
fn dialable_refuses_every_blocked_row() {
    for (input, blocked) in TABLE {
        let r = Dialable::new(input, CountryCode::NANP);
        if *blocked {
            assert_eq!(r.err(), Some(DialError::Emergency), "{input:?}");
        } else {
            assert!(r.is_ok(), "{input:?} should dial");
        }
    }
}

#[test]
fn dialable_exposes_normalised_number() {
    let d = Dialable::new("4385550142", CountryCode::NANP).unwrap();
    assert_eq!(d.number().as_e164(), "+14385550142");
}
