use std::fmt;

/// Maximum SMS length in Unicode scalar values. VoIP.ms rejects longer text (`sms_toolong`)
/// and never splits. Documentation value, not confirmed by a probe yet (spike notes, VoIP.ms).
pub const SMS_MAX_CHARS: usize = 160;
/// Provider daily API SMS limit. Documentation value, not confirmed by a probe yet.
pub const SMS_DAILY_LIMIT: u32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmsRules {
    pub max_chars: usize,
    pub daily_limit: u32,
}

impl Default for SmsRules {
    fn default() -> Self {
        Self {
            max_chars: SMS_MAX_CHARS,
            daily_limit: SMS_DAILY_LIMIT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmsTextError {
    Empty,
    TooLong { len: usize, max: usize },
}

impl fmt::Display for SmsTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("message is empty"),
            Self::TooLong { len, max } => write!(f, "message is {len} characters, limit is {max}"),
        }
    }
}

impl std::error::Error for SmsTextError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DailyUsage {
    Ok,
    Warn,
    Exhausted,
}

impl SmsRules {
    pub fn check(&self, text: &str) -> Result<(), SmsTextError> {
        if text.trim().is_empty() {
            return Err(SmsTextError::Empty);
        }
        let len = text.chars().count();
        if len > self.max_chars {
            return Err(SmsTextError::TooLong {
                len,
                max: self.max_chars,
            });
        }
        Ok(())
    }

    pub fn usage(&self, sent_last_24h: u32) -> DailyUsage {
        let sent = u64::from(sent_last_24h);
        let limit = u64::from(self.daily_limit);
        if sent >= limit {
            DailyUsage::Exhausted
        } else if sent * 100 >= limit * 80 {
            DailyUsage::Warn
        } else {
            DailyUsage::Ok
        }
    }
}
