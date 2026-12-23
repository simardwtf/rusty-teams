//! Provider-neutral phone types: numbers, emergency block, SMS rules, provider traits.
//! No network and no UI.

mod emergency;
mod number;
mod provider;
mod secret;
mod sms_rules;

pub use emergency::{DialError, Dialable, EMERGENCY_NUMBERS, is_emergency};
pub use number::{CountryCode, NumberError, PhoneNumber, normalise_dial_digits};
pub use provider::{
    AccessReport, Direction, FetchQuery, NumberRoute, OutgoingSms, ProviderError, ProviderFuture,
    ProviderNumber, ProviderSms, SendOutcome, SipAccount, SipProvider, SipRegistration, SmsPeer,
    SmsProvider, Transport,
};
pub use secret::{Scrubber, Secret};
pub use sms_rules::{DailyUsage, SMS_DAILY_LIMIT, SMS_MAX_CHARS, SmsRules, SmsTextError};
