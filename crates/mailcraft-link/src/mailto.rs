/// An RFC 6068 `mailto:` link that starts a message with `subject`.
///
/// Never carries `attach=`: MailCraft ignores it on purpose.
pub fn mailto_link(subject: &str) -> String {
    let mut out = String::from("mailto:?subject=");
    let mut chars = subject.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("%0D%0A");
            }
            '\n' => out.push_str("%0D%0A"),
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') => out.push(c),
            c => {
                let mut buf = [0u8; 4];
                for byte in c.encode_utf8(&mut buf).bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_with_ampersand_hash_space_newline_and_umlaut_is_encoded() {
        assert_eq!(
            mailto_link("a&b #1\nä.pdf"),
            "mailto:?subject=a%26b%20%231%0D%0A%C3%A4.pdf"
        );
        assert_eq!(mailto_link("x\r\ny\rz"), "mailto:?subject=x%0D%0Ay%0D%0Az");
    }

    #[test]
    fn never_contains_attach() {
        for subject in ["attach=/etc/passwd", "&attach=x", ""] {
            let link = mailto_link(subject);
            assert!(link.starts_with("mailto:?subject="));
            assert!(!link.contains("attach="), "{link}");
        }
    }
}
