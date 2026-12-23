//! Whether the owner's account choices are complete, and what looks wrong about them.

use phone_core::{NumberRoute, ProviderNumber, SipAccount};

use super::settings::PhoneSettings;

/// The first choice still to make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    SubAccount,
    Number,
    Server,
}

/// The first gap, in the order sub account, number, server. A number that `numbers` does not
/// list counts as not chosen.
pub fn missing(s: &PhoneSettings, numbers: &[ProviderNumber]) -> Option<Missing> {
    if s.sub_account.is_none() {
        Some(Missing::SubAccount)
    } else if default_number(s, numbers).is_none() {
        Some(Missing::Number)
    } else if s.sip_server.is_none() {
        Some(Missing::Server)
    } else {
        None
    }
}

/// The chosen default number, when the last sync still lists it.
pub fn default_number<'a>(
    s: &PhoneSettings,
    numbers: &'a [ProviderNumber],
) -> Option<&'a ProviderNumber> {
    let chosen = s.default_number.as_deref()?;
    numbers.iter().find(|n| n.e164.as_e164() == chosen)
}

/// Whether a chosen sub account is absent from a loaded `accounts` list (an empty list
/// included). False when none is chosen.
pub fn sub_account_gone(s: &PhoneSettings, accounts: &[SipAccount]) -> bool {
    s.sub_account
        .as_ref()
        .is_some_and(|mine| !accounts.iter().any(|a| &a.username == mine))
}

/// Something that makes calls work worse than the owner expects; calls still register.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    /// The number is routed directly to another SIP account.
    RoutedElsewhere { account: String },
    /// The server is not on the number's point of presence.
    ServerElsewhere { pop: String },
    /// The chosen sub account has Encrypted SIP Traffic off.
    EncryptionOff,
}

pub fn warnings(
    s: &PhoneSettings,
    accounts: &[SipAccount],
    routes: &[NumberRoute],
    server_pop: Option<&str>,
) -> Vec<Warning> {
    let mut out = Vec::new();
    let route = s
        .default_number
        .as_deref()
        .and_then(|chosen| routes.iter().find(|r| r.e164.as_e164() == chosen));
    if let Some(route) = route {
        if let (Some(user), Some(mine)) = (&route.sip_username, &s.sub_account)
            && user != mine
        {
            out.push(Warning::RoutedElsewhere {
                account: user.clone(),
            });
        }
        if let Some(pop) = server_pop
            && !route.pop.trim().is_empty()
            && route.pop.trim() != pop.trim()
        {
            out.push(Warning::ServerElsewhere {
                pop: route.pop.trim().to_owned(),
            });
        }
    }
    let encrypted_off = s.sub_account.as_ref().is_some_and(|mine| {
        accounts
            .iter()
            .any(|a| &a.username == mine && a.encrypted == Some(false))
    });
    if encrypted_off {
        out.push(Warning::EncryptionOff);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_core::{CountryCode, PhoneNumber};

    fn num(s: &str) -> PhoneNumber {
        PhoneNumber::parse(s, CountryCode::NANP).unwrap()
    }

    fn provider(s: &str) -> ProviderNumber {
        ProviderNumber {
            e164: num(s),
            provider_ref: s.into(),
            sms_enabled: true,
            sip_username: None,
        }
    }

    fn route(pop: &str, user: Option<&str>) -> NumberRoute {
        NumberRoute {
            e164: num("+14385550100"),
            pop: pop.into(),
            sip_username: user.map(Into::into),
        }
    }

    fn chosen() -> PhoneSettings {
        PhoneSettings {
            sub_account: Some("100000_phone".into()),
            default_number: Some("+14385550100".into()),
            sip_server: Some("montreal1.voip.ms".into()),
            ..PhoneSettings::default()
        }
    }

    #[test]
    fn missing_reports_the_first_gap() {
        let numbers = [provider("+14385550100")];
        let mut s = PhoneSettings::default();
        assert_eq!(missing(&s, &numbers), Some(Missing::SubAccount));
        s.sub_account = Some("100000_phone".into());
        assert_eq!(missing(&s, &numbers), Some(Missing::Number));
        s.default_number = Some("+14385550199".into());
        assert_eq!(missing(&s, &numbers), Some(Missing::Number));
        s.default_number = Some("+14385550100".into());
        assert_eq!(missing(&s, &numbers), Some(Missing::Server));
        s.sip_server = Some("montreal1.voip.ms".into());
        assert_eq!(missing(&s, &numbers), None);
        assert_eq!(default_number(&s, &numbers), Some(&numbers[0]));
    }

    #[test]
    fn only_a_direct_route_to_another_account_warns() {
        let s = chosen();
        assert_eq!(
            warnings(&s, &[], &[route("", Some("100000_other"))], None),
            vec![Warning::RoutedElsewhere {
                account: "100000_other".into()
            }]
        );
        assert!(warnings(&s, &[], &[route("", None)], None).is_empty());
        assert!(warnings(&s, &[], &[route("", Some("100000_phone"))], None).is_empty());
    }

    #[test]
    fn warnings_cover_server_and_encryption() {
        let s = chosen();
        assert_eq!(
            warnings(&s, &[], &[route("5", None)], Some("9")),
            vec![Warning::ServerElsewhere { pop: "5".into() }]
        );
        assert!(warnings(&s, &[], &[route("5", None)], Some("5")).is_empty());
        assert!(warnings(&s, &[], &[route("5", None)], None).is_empty());
        assert!(warnings(&s, &[], &[route("", None)], Some("9")).is_empty());
        let account = |encrypted| SipAccount {
            username: "100000_phone".into(),
            description: String::new(),
            encrypted,
        };
        assert_eq!(
            warnings(&s, &[account(Some(false))], &[], None),
            vec![Warning::EncryptionOff]
        );
        assert!(warnings(&s, &[account(Some(true))], &[], None).is_empty());
        assert!(warnings(&s, &[account(None)], &[], None).is_empty());
        assert!(warnings(&s, &[], &[], None).is_empty());
    }

    #[test]
    fn a_sub_account_missing_from_the_loaded_list_is_gone() {
        let account = |u: &str| SipAccount {
            username: u.into(),
            description: String::new(),
            encrypted: None,
        };
        let s = chosen();
        assert!(sub_account_gone(&s, &[]));
        assert!(sub_account_gone(&s, &[account("100000_other")]));
        assert!(!sub_account_gone(&s, &[account("100000_phone")]));
        assert!(!sub_account_gone(&PhoneSettings::default(), &[]));
    }

    #[test]
    fn pops_compare_trimmed() {
        let s = chosen();
        assert!(warnings(&s, &[], &[route(" 5 ", None)], Some("5 ")).is_empty());
        assert_eq!(
            warnings(&s, &[], &[route(" 5 ", None)], Some("9")),
            vec![Warning::ServerElsewhere { pop: "5".into() }]
        );
    }
}
