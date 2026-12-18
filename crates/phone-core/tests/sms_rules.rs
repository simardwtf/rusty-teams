use phone_core::{DailyUsage, SMS_DAILY_LIMIT, SMS_MAX_CHARS, SmsRules, SmsTextError};

fn rules() -> SmsRules {
    SmsRules {
        max_chars: 10,
        daily_limit: 100,
    }
}

#[test]
fn defaults_match_constants() {
    let d = SmsRules::default();
    assert_eq!(
        (d.max_chars, d.daily_limit),
        (SMS_MAX_CHARS, SMS_DAILY_LIMIT)
    );
    assert_eq!((SMS_MAX_CHARS, SMS_DAILY_LIMIT), (160, 100));
}

#[test]
fn length_rules() {
    let r = rules();
    assert_eq!(r.check(""), Err(SmsTextError::Empty));
    assert_eq!(r.check("  \n"), Err(SmsTextError::Empty));
    assert_eq!(r.check(&"a".repeat(10)), Ok(()));
    assert_eq!(
        r.check(&"a".repeat(11)),
        Err(SmsTextError::TooLong { len: 11, max: 10 })
    );
}

#[test]
fn emoji_counts_as_one_scalar_value() {
    let r = rules();
    assert_eq!(r.check(&"😀".repeat(10)), Ok(()));
    assert_eq!(
        r.check(&"😀".repeat(11)),
        Err(SmsTextError::TooLong { len: 11, max: 10 })
    );
}

#[test]
fn usage_thresholds() {
    let r = rules();
    assert_eq!(r.usage(0), DailyUsage::Ok);
    assert_eq!(r.usage(79), DailyUsage::Ok);
    assert_eq!(r.usage(80), DailyUsage::Warn);
    assert_eq!(r.usage(99), DailyUsage::Warn);
    assert_eq!(r.usage(100), DailyUsage::Exhausted);
    assert_eq!(r.usage(u32::MAX), DailyUsage::Exhausted);
}
