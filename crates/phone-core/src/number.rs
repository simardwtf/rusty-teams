use std::fmt;

/// Country calling code applied to inputs that have no leading `+`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CountryCode(pub u16);

impl CountryCode {
    /// North American Numbering Plan (Canada, US).
    pub const NANP: CountryCode = CountryCode(1);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberError {
    Empty,
    InvalidChar,
    TooShort,
    TooLong,
}

impl fmt::Display for NumberError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "number is empty",
            Self::InvalidChar => "number contains an invalid character",
            Self::TooShort => "number is too short",
            Self::TooLong => "number is too long",
        })
    }
}

impl std::error::Error for NumberError {}

/// E.164 number: `+` and 8–15 ASCII digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PhoneNumber {
    e164: String,
    cc_len: usize,
}

impl PhoneNumber {
    pub fn parse(input: &str, default_country: CountryCode) -> Result<Self, NumberError> {
        let norm = normalise_dial_digits(input)?;
        let digits = match norm.strip_prefix('+') {
            Some(d) => d.to_owned(),
            None if let Some(rest) = strip_exit_prefix(&norm) => rest.to_owned(),
            None => {
                let cc = default_country.0.to_string();
                if cc == "1" && norm.len() == 11 && norm.starts_with('1') {
                    norm
                } else {
                    format!("{cc}{norm}")
                }
            }
        };
        if digits.starts_with('0') {
            return Err(NumberError::InvalidChar);
        }
        if digits.len() < 8 {
            return Err(NumberError::TooShort);
        }
        if digits.len() > 15 {
            return Err(NumberError::TooLong);
        }
        let cc_len = calling_code_len(&digits);
        Ok(Self {
            e164: format!("+{digits}"),
            cc_len,
        })
    }

    pub fn as_e164(&self) -> &str {
        &self.e164
    }

    /// Digits after the country calling code.
    pub fn national(&self) -> &str {
        &self.e164[1 + self.cc_len..]
    }
}

impl fmt::Display for PhoneNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.e164)
    }
}

/// Strips an international exit prefix (`0011`, `011`, `00`) from a digit string.
pub(crate) fn strip_exit_prefix(digits: &str) -> Option<&str> {
    ["0011", "011", "00"]
        .iter()
        .find_map(|p| digits.strip_prefix(p))
}

/// Length (1–3) of the country calling code at the start of `digits`.
fn calling_code_len(digits: &str) -> usize {
    let b = digits.as_bytes();
    let two = (b[0] - b'0') * 10 + (b[1] - b'0');
    match b[0] {
        b'1' | b'7' => 1,
        b'2' => {
            if matches!(two, 20 | 27) {
                2
            } else {
                3
            }
        }
        b'3' => {
            if matches!(two, 30..=34 | 36 | 39) {
                2
            } else {
                3
            }
        }
        b'4' => {
            if matches!(two, 40 | 41 | 43..=49) {
                2
            } else {
                3
            }
        }
        b'5' => {
            if (51..=58).contains(&two) {
                2
            } else {
                3
            }
        }
        b'6' => {
            if two <= 66 {
                2
            } else {
                3
            }
        }
        b'8' => {
            if matches!(two, 81 | 82 | 84 | 86) {
                2
            } else {
                3
            }
        }
        b'9' => {
            if matches!(two, 90..=95 | 98) {
                2
            } else {
                3
            }
        }
        _ => 3,
    }
}

/// Reduces a dial string to ASCII digits with at most one leading `+`.
/// Only ASCII digits are accepted; any other character is `InvalidChar`.
pub fn normalise_dial_digits(input: &str) -> Result<String, NumberError> {
    let s = input.trim();
    let mut rest = s;
    let mut is_sip = false;
    for prefix in ["sips:", "sip:", "tel:"] {
        if rest.len() >= prefix.len()
            && rest.is_char_boundary(prefix.len())
            && rest[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            is_sip = prefix.starts_with("sip");
            rest = &rest[prefix.len()..];
            break;
        }
    }
    if is_sip && let Some((user, _)) = rest.split_once('@') {
        rest = user;
    }
    if let Some((head, _)) = rest.split_once(';') {
        rest = head;
    }
    let cleaned: String = rest
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')' | '\t'))
        .collect();
    let mut body = cleaned.as_str();
    for p in ["*67", "*82"] {
        if let Some(r) = body.strip_prefix(p) {
            body = r;
            break;
        }
    }
    if body.is_empty() {
        return Err(NumberError::Empty);
    }
    let digits = body.strip_prefix('+').unwrap_or(body);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NumberError::InvalidChar);
    }
    Ok(body.to_owned())
}
