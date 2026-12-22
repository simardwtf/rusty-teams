use std::sync::Arc;

use phone_core::{Scrubber, Secret, SipProvider, SmsProvider};

#[test]
fn scrubs_api_password_param() {
    let s = Scrubber::default();
    let out = s.scrub("GET /rest.php?api_username=a@b.c&api_password=hunter2&method=getSMS failed");
    assert_eq!(
        out,
        "GET /rest.php?api_username=a@b.c&api_password=***&method=getSMS failed"
    );
    assert!(!out.contains("hunter2"));
}

#[test]
fn scrubs_registered_secrets_everywhere() {
    let mut s = Scrubber::default();
    s.add(&Secret::new("s3cr3t-sip".into()));
    s.add(&Secret::new(String::new()));
    let out = s.scrub("auth_pass=s3cr3t-sip and again s3cr3t-sip");
    assert_eq!(out, "auth_pass=*** and again ***");
}

#[test]
fn unrelated_text_unchanged() {
    let mut s = Scrubber::default();
    s.add(&Secret::new("s3cr3t".into()));
    let t = "registered ok; method=getSMS";
    assert_eq!(s.scrub(t), t);
}

#[test]
fn secret_exposes_value() {
    assert_eq!(Secret::new("x".into()).expose(), "x");
}

#[test]
fn providers_are_object_safe() {
    fn _sms(_: Arc<dyn SmsProvider>) {}
    fn _sip(_: Arc<dyn SipProvider>) {}
}

#[test]
fn param_name_is_case_insensitive() {
    let out = Scrubber::default().scrub("x?API_Password=abc&y=1");
    assert_eq!(out, "x?API_Password=***&y=1");
}
