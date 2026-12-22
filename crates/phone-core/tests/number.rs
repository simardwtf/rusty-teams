use phone_core::{CountryCode, NumberError, PhoneNumber, normalise_dial_digits};

#[test]
fn national_input_gets_default_country() {
    let n = PhoneNumber::parse("4385550199", CountryCode::NANP).unwrap();
    assert_eq!(n.as_e164(), "+14385550199");
    assert_eq!(n.national(), "4385550199");
}

#[test]
fn nanp_eleven_digits_not_doubled() {
    let n = PhoneNumber::parse("1 (438) 555-0199", CountryCode::NANP).unwrap();
    assert_eq!(n.as_e164(), "+14385550199");
}

#[test]
fn international_kept_and_default_ignored() {
    let n = PhoneNumber::parse("+44 20 7946 0000", CountryCode::NANP).unwrap();
    assert_eq!(n.as_e164(), "+442079460000");
    assert_eq!(n.national(), "2079460000");
}

#[test]
fn errors() {
    let c = CountryCode::NANP;
    assert_eq!(PhoneNumber::parse("", c), Err(NumberError::Empty));
    assert_eq!(
        PhoneNumber::parse("43855A0199", c),
        Err(NumberError::InvalidChar)
    );
    assert_eq!(
        PhoneNumber::parse("１２３４５６７８９０", c),
        Err(NumberError::InvalidChar)
    );
    assert_eq!(PhoneNumber::parse("+1234", c), Err(NumberError::TooShort));
    assert_eq!(
        PhoneNumber::parse("+1234567890123456", c),
        Err(NumberError::TooLong)
    );
    assert_eq!(
        PhoneNumber::parse("1234567890123456", c),
        Err(NumberError::TooLong)
    );
}

#[test]
fn normalise_forms() {
    assert_eq!(
        normalise_dial_digits("tel:+1-438-555.0199").unwrap(),
        "+14385550199"
    );
    assert_eq!(
        normalise_dial_digits("sip:4385550199@h.example;transport=tls").unwrap(),
        "4385550199"
    );
    assert_eq!(
        normalise_dial_digits("*67 438 555 0199").unwrap(),
        "4385550199"
    );
    assert_eq!(normalise_dial_digits("   "), Err(NumberError::Empty));
    assert_eq!(normalise_dial_digits("4+3"), Err(NumberError::InvalidChar));
}

#[test]
fn exit_prefix_is_not_a_country_code() {
    let c = CountryCode::NANP;
    assert_eq!(
        PhoneNumber::parse("011 44 20 7946 0000", c)
            .unwrap()
            .as_e164(),
        "+442079460000"
    );
    assert_eq!(
        PhoneNumber::parse("0044 20 7946 0000", c)
            .unwrap()
            .as_e164(),
        "+442079460000"
    );
}
