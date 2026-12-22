//! The one server address the vault browser may show.

use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AddressError {
    #[error("not a web address")]
    Invalid,
    #[error("only https addresses are accepted")]
    Scheme,
    #[error("the address must not contain a user name or password")]
    Userinfo,
    #[error("http is accepted only for this computer (localhost or 127.0.0.1)")]
    InsecureHttp,
    #[error("the demo accepts only an address on this computer")]
    NotLoopback,
}

/// The web vault's address: https, or http on loopback, without credentials. Its origin is the
/// only one the browser may show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerAddress(Url);

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl ServerAddress {
    /// `demo` narrows the accepted addresses to loopback.
    pub fn parse(text: &str, demo: bool) -> Result<ServerAddress, AddressError> {
        let mut url = Url::parse(text.trim()).map_err(|_| AddressError::Invalid)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(if url.cannot_be_a_base() || url.host().is_none() {
                AddressError::Invalid
            } else {
                AddressError::Scheme
            });
        }
        if url.host().is_none() {
            return Err(AddressError::Invalid);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(AddressError::Userinfo);
        }
        let loopback = is_loopback(&url);
        if demo && !loopback {
            return Err(AddressError::NotLoopback);
        }
        if url.scheme() == "http" && !loopback {
            return Err(AddressError::InsecureHttp);
        }
        url.set_fragment(None);
        Ok(ServerAddress(url))
    }

    /// The address the browser starts on.
    pub fn start_url(&self) -> &str {
        self.0.as_str()
    }

    /// The host name, without port.
    pub fn host(&self) -> String {
        self.0.host_str().unwrap_or_default().to_owned()
    }

    /// `scheme://host[:port]`, the form the browser reports as an origin.
    pub fn origin(&self) -> String {
        self.0.origin().ascii_serialization()
    }

    /// Whether `url` has this address's origin.
    pub fn allows(&self, url: &str) -> bool {
        // `blob:` URLs inherit the origin of their creator, so only the web schemes count.
        Url::parse(url).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https") && url.origin() == self.0.origin()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_and_loopback_http_are_accepted() {
        for text in [
            "https://vault.example.test",
            "https://vault.example.test:8443/app",
            "http://127.0.0.1:18787",
            "http://localhost:8080",
            "http://[::1]:9000",
            "  https://vault.example.test  ",
        ] {
            assert!(ServerAddress::parse(text, false).is_ok(), "{text}");
        }
    }

    #[test]
    fn plain_http_elsewhere_is_refused() {
        for text in [
            "http://vault.example.test",
            "http://192.168.1.5",
            "http://localhost.evil.test",
        ] {
            assert_eq!(
                ServerAddress::parse(text, false),
                Err(AddressError::InsecureHttp),
                "{text}"
            );
        }
    }

    #[test]
    fn userinfo_and_other_schemes_are_refused() {
        assert_eq!(
            ServerAddress::parse("https://me:pw@vault.example.test", false),
            Err(AddressError::Userinfo)
        );
        assert_eq!(
            ServerAddress::parse("https://me@vault.example.test", false),
            Err(AddressError::Userinfo)
        );
        for text in [
            "file:///etc/passwd",
            "ftp://vault.example.test",
            "data:text/html,x",
            "javascript:alert(1)",
        ] {
            assert!(ServerAddress::parse(text, false).is_err(), "{text}");
        }
        assert_eq!(
            ServerAddress::parse("vault.example.test", false),
            Err(AddressError::Invalid)
        );
        assert_eq!(ServerAddress::parse("", false), Err(AddressError::Invalid));
    }

    #[test]
    fn allows_only_the_same_origin() {
        let address = ServerAddress::parse("https://vault.example.test/app", false).unwrap();
        assert!(address.allows("https://vault.example.test/"));
        assert!(address.allows("https://vault.example.test:443/#/login"));
        assert!(address.allows("https://VAULT.example.test/x?y=1"));
        for url in [
            "https://vault.example.test:8443/",
            "http://vault.example.test/",
            "https://sub.vault.example.test/",
            "https://vault.example.test.evil/",
            "https://vault.example.test@evil.test/",
            "data:text/html,x",
            "file:///etc/passwd",
            "about:blank",
            "blob:https://vault.example.test/1",
            "not a url",
        ] {
            assert!(!address.allows(url), "{url}");
        }
    }

    #[test]
    fn demo_accepts_loopback_only() {
        assert!(ServerAddress::parse("http://127.0.0.1:18787", true).is_ok());
        assert!(ServerAddress::parse("https://localhost:18790", true).is_ok());
        assert_eq!(
            ServerAddress::parse("https://vault.example.test", true),
            Err(AddressError::NotLoopback)
        );
    }
}
