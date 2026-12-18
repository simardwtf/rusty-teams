use phone_core::{CountryCode, PhoneNumber, SmsPeer};

#[test]
fn other_is_sanitised_and_never_collides_with_e164() {
    assert_eq!(
        SmsPeer::other("BELLALERTS"),
        Some(SmsPeer::Other("BELLALERTS".into()))
    );
    assert_eq!(
        SmsPeer::other("+12345"),
        Some(SmsPeer::Other("12345".into()))
    );
    assert_eq!(
        SmsPeer::other("a".repeat(40).as_str()).unwrap().key().len(),
        16
    );
    assert_eq!(SmsPeer::other(" -+! "), None);
    assert_eq!(SmsPeer::other("é"), None);
    assert!(!SmsPeer::other("+1438555").unwrap().key().starts_with('+'));
}

#[test]
fn key_round_trips() {
    let n = PhoneNumber::parse("+14385550100", CountryCode::NANP).unwrap();
    for p in [
        SmsPeer::Number(n),
        SmsPeer::Other("12345".into()),
        SmsPeer::Other("BELLALERTS".into()),
    ] {
        assert_eq!(SmsPeer::from_key(p.key()), Some(p));
    }
    assert_eq!(SmsPeer::from_key("not ok"), None);
    assert_eq!(SmsPeer::from_key("+12"), None);
}
