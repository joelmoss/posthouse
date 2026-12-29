//! Which Address mail to a recipient goes to (docs/adr/0019). Postfix's
//! recipient check and the ingest worker both use it, so the two never
//! disagree.

/// How an address is compared with another, since case is ignored. Everything that compares whom
/// mail is to goes by this: Postgres's `lower` differs for a few letters, such as a sigma that ends
/// a word.
pub(crate) fn ignoring_case(address: &str) -> String {
    address.to_lowercase()
}

/// The Address a recipient's mail goes to.
#[derive(Debug, PartialEq, Eq)]
pub struct BaseAddress {
    pub local_part: String,
    pub domain: String,
}

impl BaseAddress {
    /// The Address mail to `recipient` goes to: in lower case, its local
    /// part unquoted, and with anything from the first `+` in it dropped,
    /// so `"Joel+News"@Example.com` goes to `joel@example.com`. Nothing for
    /// a key that isn't a whole address, such as `@example.com` or `joel@`.
    /// `+news@example.com` goes to an empty local part, which no Address
    /// has.
    pub fn of(recipient: &str) -> Option<Self> {
        let (local_part, domain) = recipient.rsplit_once('@')?;
        let local_part = unquoted(local_part);
        if local_part.is_empty() || domain.is_empty() {
            return None;
        }
        let base = local_part.split('+').next().unwrap_or_default();
        Some(Self {
            local_part: base.to_lowercase(),
            domain: domain.to_lowercase(),
        })
    }

    pub fn address(&self) -> String {
        format!("{}@{}", self.local_part, self.domain)
    }
}

/// A local part without the quotes SMTP may put round it, and their
/// backslash escapes: `"a\"b"` is `a"b`.
fn unquoted(local_part: &str) -> String {
    let Some(inner) = local_part
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return local_part.to_owned();
    };
    let mut text = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        text.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(recipient: &str) -> Option<String> {
        BaseAddress::of(recipient).map(|base| base.address())
    }

    #[test]
    fn the_base_address_drops_case_quotes_and_the_plus_part() {
        assert_eq!(
            base("Joel@Example.com").as_deref(),
            Some("joel@example.com")
        );
        assert_eq!(
            base("joel+news+x@example.com").as_deref(),
            Some("joel@example.com")
        );
        assert_eq!(
            base("\"Joel+News letter\"@example.com").as_deref(),
            Some("joel@example.com")
        );
        assert_eq!(
            base("\"a\\\"b\"@example.com").as_deref(),
            Some("a\"b@example.com")
        );
        assert_eq!(base("+news@example.com").as_deref(), Some("@example.com"));
    }

    #[test]
    fn a_key_that_isnt_a_whole_address_has_none() {
        assert_eq!(base("@example.com"), None);
        assert_eq!(base("joel@"), None);
        assert_eq!(base("example.com"), None);
    }
}
