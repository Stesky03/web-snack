//! Link-Generator. See `LINK_GENERATOR.md`.
//!
//! Only the robots.txt `Allow` / `Disallow` rules have behaviour so far.

use std::collections::HashSet;

use url::Url;

pub struct LinkGenerator {
    /// URLs queued or in flight.
    pub pending: HashSet<Url>,
    /// Domains never to crawl, with all their subdomains.
    pub blacklist: Vec<String>,
}

/// Whether `host` is a blacklisted domain or a subdomain of one.
pub fn is_blacklisted(host: &str, blacklist: &[String]) -> bool {
    let host = host.trim_end_matches('.');
    blacklist.iter().any(|domain| {
        host.strip_suffix(domain.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// Whether `path` (URL path plus `?query`) may be fetched.
///
/// The longest matching rule wins, `Allow` wins a tie, and a path that
/// matches no rule is allowed.
pub fn is_allowed(path: &str, allow: &[String], disallow: &[String]) -> bool {
    let longest = |rules: &[String]| {
        rules
            .iter()
            .filter(|rule| !rule.is_empty() && matches(rule, path))
            .map(|rule| rule.len())
            .max()
    };
    // `None` (no match) sorts below every `Some`.
    longest(allow) >= longest(disallow)
}

/// Whether `rule` matches `path` from its start. `*` matches any run of
/// characters; a final `$` requires the match to reach the end of `path`.
fn matches(rule: &str, path: &str) -> bool {
    let (rule, anchored) = match rule.strip_suffix('$') {
        Some(stripped) => (stripped, true),
        None => (rule, false),
    };

    // The literal pieces between the `*`s. The first must be a prefix.
    let mut pieces = rule.split('*').peekable();
    let Some(mut rest) = path.strip_prefix(pieces.next().unwrap_or_default()) else {
        return false;
    };
    if pieces.peek().is_none() {
        return !anchored || rest.is_empty();
    }

    // Each later piece is taken at its first occurrence, except an anchored
    // last piece, which must end the path.
    while let Some(piece) = pieces.next() {
        if anchored && pieces.peek().is_none() {
            return rest.ends_with(piece);
        }
        let Some(start) = rest.find(piece) else {
            return false;
        };
        rest = &rest[start + piece.len()..];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(list: &[&str]) -> Vec<String> {
        list.iter().map(|rule| rule.to_string()).collect()
    }

    #[test]
    fn blacklist_file() {
        let list = crate::parameters::load_blacklist("blacklist.json").unwrap();
        assert!(is_blacklisted("wikipedia.org", &list));
        assert!(is_blacklisted("it.m.wikipedia.org", &list));
        assert!(!is_blacklisted("notwikipedia.org", &list));
        assert!(!is_blacklisted("wikipedia.org.example.com", &list));
    }

    #[test]
    fn prefix() {
        assert!(matches("/search", "/search"));
        assert!(matches("/search", "/searching?q=x"));
        assert!(!matches("/search", "/a/search"));
        assert!(!matches("/Search", "/search"));
    }

    #[test]
    fn star() {
        assert!(matches("/*?sort=", "/list?sort=up"));
        assert!(!matches("/*?sort=", "/list?page=2"));
        assert!(matches("/a*b*c", "/a-b-c-d"));
        assert!(!matches("/a*b*c", "/a-c-b"));
        assert!(matches("/a*", "/a"));
    }

    #[test]
    fn dollar() {
        assert!(matches("/$", "/"));
        assert!(!matches("/$", "/a"));
        assert!(matches("/*.pdf$", "/a.pdf/b.pdf"));
        assert!(!matches("/*.pdf$", "/b.pdf?x=1"));
        assert!(!matches("/a*a$", "/a"));
        assert!(matches("/a*$", "/abc"));
    }

    #[test]
    fn precedence() {
        let allow = rules(&["/search/about", "/tie"]);
        let disallow = rules(&["/search", "/tie"]);
        assert!(is_allowed("/articles/1", &allow, &disallow));
        assert!(!is_allowed("/search?q=x", &allow, &disallow));
        assert!(is_allowed("/search/about", &allow, &disallow));
        assert!(is_allowed("/tie", &allow, &disallow));
    }

    #[test]
    fn block_all_and_empty_rules() {
        assert!(!is_allowed("/a", &[], &rules(&["/"])));
        assert!(is_allowed("/a", &[], &rules(&[""])));
        assert!(is_allowed("/a", &[], &[]));
    }
}
