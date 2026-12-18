use zeroize::Zeroize;

/// A credential. Deliberately no `Debug`, `Display`, `Clone` or `Serialize`; zeroed on drop.
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Redacts registered secrets and `api_password=…` parameters from diagnostic text.
#[derive(Default)]
pub struct Scrubber {
    secrets: Vec<Secret>,
}

const MASK: &str = "***";
const PARAM: &str = "api_password=";

fn find_param(s: &str) -> Option<usize> {
    s.as_bytes()
        .windows(PARAM.len())
        .position(|w| w.eq_ignore_ascii_case(PARAM.as_bytes()))
}

impl Scrubber {
    pub fn add(&mut self, secret: &Secret) {
        if secret.expose().is_empty() {
            return;
        }
        self.secrets.push(Secret::new(secret.expose().to_owned()));
        // Longest first so a secret containing another is masked whole.
        self.secrets
            .sort_by_key(|s| std::cmp::Reverse(s.expose().len()));
    }

    /// Byte length of the longest registered secret (0 if none).
    pub fn max_secret_len(&self) -> usize {
        self.secrets.first().map_or(0, |s| s.expose().len())
    }

    pub fn scrub(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = find_param(rest) {
            out.push_str(&rest[..i + PARAM.len()]);
            out.push_str(MASK);
            let after = &rest[i + PARAM.len()..];
            let end = after
                .find(|c: char| c == '&' || c.is_whitespace())
                .unwrap_or(after.len());
            rest = &after[end..];
        }
        out.push_str(rest);
        for s in &self.secrets {
            if out.contains(s.expose()) {
                out = out.replace(s.expose(), MASK);
            }
        }
        out
    }
}
