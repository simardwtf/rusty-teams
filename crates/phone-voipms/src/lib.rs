//! VoIP.ms REST client: SMS (`SmsProvider`) and SIP settings (`SipProvider`).
//!
//! The API password is a URL query value with GET and a form field with POST. Neither URL
//! nor body is ever logged, formatted or put in an error, and every transport error is
//! rebuilt from its kind only (see `errors.rs`).

mod client;
mod errors;
mod wire;

pub use client::{
    DEFAULT_HTTP_METHOD, GET_SMS_LIMIT, HttpMethod, MAX_WINDOW_DAYS, SipServer, Timeouts,
    VoipMsClient,
};
