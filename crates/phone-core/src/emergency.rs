use std::fmt;

use crate::number::{
    CountryCode, NumberError, PhoneNumber, normalise_dial_digits, strip_exit_prefix,
};

/// Emergency numbers refused for dialling (North America, EU, UK, AU, and common national ones).
pub const EMERGENCY_NUMBERS: &[&str] = &[
    "911", "933", "988", "112", "999", "000", "110", "119", "118", "100", "101", "102", "108",
    "15", "17", "18",
];

/// True when the input is an emergency number, with or without a country code.
///
/// Fails closed: when the input does not normalise, the match runs on its digits alone
/// (full-width digits folded to ASCII, everything else dropped).
pub fn is_emergency(input: &str) -> bool {
    let (digits, has_plus) = match normalise_dial_digits(input) {
        Ok(n) => (n.trim_start_matches('+').to_owned(), n.starts_with('+')),
        Err(_) => (
            input
                .chars()
                .filter_map(|c| match c {
                    '0'..='9' => Some(c),
                    '\u{FF10}'..='\u{FF19}' => char::from_u32(c as u32 - 0xFF10 + '0' as u32),
                    _ => None,
                })
                .collect(),
            false,
        ),
    };
    if matches_emergency(&digits) {
        return true;
    }
    // International exit prefix (011, 0011, 00) before a country code.
    !has_plus && strip_exit_prefix(&digits).is_some_and(matches_emergency)
}

fn matches_emergency(digits: &str) -> bool {
    EMERGENCY_NUMBERS
        .iter()
        .any(|e| match digits.strip_suffix(e) {
            Some(prefix) => prefix.len() <= 3,
            None => false,
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialError {
    Emergency,
    Number(NumberError),
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Emergency => f.write_str("emergency numbers cannot be dialled from this app"),
            Self::Number(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for DialError {}

impl From<NumberError> for DialError {
    fn from(e: NumberError) -> Self {
        Self::Number(e)
    }
}

/// A number that passed the emergency block. Only `new` constructs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialable(PhoneNumber);

impl Dialable {
    pub fn new(input: &str, default_country: CountryCode) -> Result<Self, DialError> {
        if is_emergency(input) {
            return Err(DialError::Emergency);
        }
        Ok(Self(PhoneNumber::parse(input, default_country)?))
    }

    pub fn number(&self) -> &PhoneNumber {
        &self.0
    }
}
