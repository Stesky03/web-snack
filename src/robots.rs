use std::time::Duration;

use url::Url;

use crate::request::{Outcome, Reason};

/// Meaning of a robots.txt request.
#[derive(Debug, Clone, PartialEq)]
pub enum Robots {
    Found {
        raw: String,
        delay: Option<Duration>,
        /// New links to follow; also exceptions to `disallow`.
        allow: Vec<String>,
        /// Patterns matched by the Link-Generator.
        disallow: Vec<String>,
    },
    AllowAll,
    DisallowAll,
    /// Try again later.
    Unavailable,
    /// 2xx with a wrong or missing type, or an oversized body; permanent redirect to another site.
    /// Holds the reason, for people to read.
    Banned(String),
}

/// Interprets the outcome of a `Kind::Robots` request.
pub fn from_outcome(outcome: Outcome, user_agent: &str) -> Robots {
    match outcome {
        Outcome::Ok(content, _) => parse(content.html, user_agent),
        Outcome::RequestFailure(metadata, Reason::WrongType) => {
            let found = metadata.content_type.unwrap_or("none".into());
            Robots::Banned(format!("wrong type: {found}"))
        }
        Outcome::RequestFailure(_, Reason::TooLarge) => Robots::Banned("too large".into()),
        Outcome::RequestFailure(metadata, Reason::Status) => match metadata.status {
            301 | 308 => Robots::Banned(format!("redirect: {}", metadata.final_url)),
            401 | 403 => Robots::DisallowAll,
            429 => Robots::Unavailable,
            400..=499 => Robots::AllowAll,
            _ => Robots::Unavailable,
        },
        Outcome::NetworkError(_) => Robots::Unavailable,
    }
}

/// Home page of the other site a robots.txt redirects to: a new link.
pub fn redirect_target(outcome: &Outcome) -> Option<Url> {
    let Outcome::RequestFailure(metadata, Reason::Status) = outcome else {
        return None;
    };
    if !matches!(metadata.status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    metadata.final_url.join("/").ok()
}

#[derive(Default)]
struct Group {
    delay: Option<Duration>,
    allow: Vec<String>,
    disallow: Vec<String>,
}

/// Keeps the groups naming us or, if there are none, the `*` groups.
fn parse(raw: String, user_agent: &str) -> Robots {
    // "web-snack/0.1" is named "web-snack" in robots.txt.
    let name = user_agent.split(['/', ' ']).next().unwrap_or_default();

    let (mut ours, mut everyone) = (None, Group::default());
    // Which groups the current line belongs to.
    let (mut in_ours, mut in_everyone) = (false, false);
    // Consecutive `User-agent` lines share one group.
    let mut reading_agents = false;

    for line in raw.trim_start_matches('\u{feff}').split(['\n', '\r']) {
        let line = line.split('#').next().unwrap_or_default();
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());

        match key.as_str() {
            "user-agent" => {
                if !reading_agents {
                    (in_ours, in_everyone) = (false, false);
                }
                reading_agents = true;
                if value == "*" {
                    in_everyone = true;
                } else if value.eq_ignore_ascii_case(name) {
                    in_ours = true;
                    ours.get_or_insert_with(Group::default);
                }
            }
            "allow" | "disallow" | "crawl-delay" => {
                reading_agents = false;
                if let Some(group) = ours.as_mut().filter(|_| in_ours) {
                    add_rule(group, &key, value);
                }
                if in_everyone {
                    add_rule(&mut everyone, &key, value);
                }
            }
            _ => {}
        }
    }

    let Group {
        delay,
        allow,
        disallow,
    } = ours.unwrap_or(everyone);
    Robots::Found {
        raw,
        delay,
        allow,
        disallow,
    }
}

fn add_rule(group: &mut Group, key: &str, value: &str) {
    match key {
        "allow" if !value.is_empty() => group.allow.push(value.to_owned()),
        "disallow" if !value.is_empty() => group.disallow.push(value.to_owned()),
        "crawl-delay" => {
            let seconds = value.parse::<f64>().ok();
            let delay = seconds.and_then(|s| Duration::try_from_secs_f64(s).ok());
            // If repeated, the longest wins.
            group.delay = group.delay.max(delay);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::{
        content::Content,
        metadata::Metadata,
        request::{NetworkError, NetworkKind},
    };

    fn metadata(status: u16) -> Metadata {
        let url = Url::parse("http://a.com/robots.txt").unwrap();
        Metadata {
            final_url: url.clone(),
            url,
            status,
            content_type: None,
            bytes: 0,
            elapsed: Duration::ZERO,
            fetched_at: SystemTime::now(),
        }
    }

    /// Parses `text` as "web-snack/0.1": (delay in ms, allow, disallow).
    fn read(text: &str) -> (Option<u128>, Vec<String>, Vec<String>) {
        let content = Content { html: text.into() };
        match from_outcome(Outcome::Ok(content, metadata(200)), "web-snack/0.1") {
            Robots::Found { raw, delay, allow, disallow } => {
                assert_eq!(raw, text);
                (delay.map(|d| d.as_millis()), allow, disallow)
            }
            other => panic!("{other:?}"),
        }
    }

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn our_group_replaces_everyone() {
        let text = "User-agent: *\nCrawl-delay: 9\nDisallow: /a\n\nUser-agent: Web-Snack\nAllow: /b\n";
        assert_eq!(read(text), (None, list(&["/b"]), vec![]));
        let empty = "User-agent: web-snack\nDisallow:\n\nUser-agent: *\nDisallow: /\n";
        assert_eq!(read(empty), (None, vec![], vec![]));
    }

    #[test]
    fn everyone_is_the_fallback() {
        let text = "User-agent: other\nDisallow: /x\nUser-agent: *\nDisallow: /a # note\nDisallow: /b\n";
        assert_eq!(read(text), (None, vec![], list(&["/a", "/b"])));
    }

    #[test]
    fn consecutive_agents_share_a_group() {
        let text = "User-agent: web-snack\nSitemap: http://a.com/s\nUser-agent: other\nDisallow: /a\nUser-agent: other\nDisallow: /b\n";
        assert_eq!(read(text).2, list(&["/a"]));
    }

    #[test]
    fn repeated_groups_are_merged() {
        let text = "User-agent: web-snack\nDisallow: /a\nUser-agent: other\nDisallow: /x\nUser-agent: web-snack\nDisallow: /b\n";
        assert_eq!(read(text).2, list(&["/a", "/b"]));
    }

    #[test]
    fn delays() {
        assert_eq!(read("\u{feff}User-agent: *\r\ncrawl-delay : 0.5\r\n").0, Some(500));
        assert_eq!(read("User-agent: *\nCrawl-delay: 5\nCrawl-delay: 2\n").0, Some(5000));
        for bad in ["-1", "NaN", "inf", "1e40", "soon", ""] {
            assert_eq!(read(&format!("User-agent: *\nCrawl-delay: {bad}\n")).0, None);
        }
    }

    #[test]
    fn redirect_targets() {
        let target = |code| {
            let mut metadata = metadata(code);
            metadata.final_url = Url::parse("https://b.com/robots.txt").unwrap();
            let outcome = Outcome::RequestFailure(metadata, Reason::Status);
            redirect_target(&outcome).map(String::from)
        };
        for code in [301, 302, 303, 307, 308] {
            assert_eq!(target(code).as_deref(), Some("https://b.com/"));
        }
        assert_eq!(target(404), None);
    }

    #[test]
    fn failures() {
        let status = |code| from_outcome(Outcome::RequestFailure(metadata(code), Reason::Status), "w");
        assert_eq!(status(401), Robots::DisallowAll);
        assert_eq!(status(403), Robots::DisallowAll);
        assert_eq!(status(404), Robots::AllowAll);
        assert_eq!(status(410), Robots::AllowAll);
        assert_eq!(status(429), Robots::Unavailable);
        let redirect = Robots::Banned("redirect: http://a.com/robots.txt".into());
        assert_eq!(status(301), redirect);
        assert_eq!(status(308), redirect);
        for temporary in [302, 303, 307] {
            assert_eq!(status(temporary), Robots::Unavailable);
        }
        assert_eq!(status(503), Robots::Unavailable);
        let mut html = metadata(200);
        html.content_type = Some("text/html".into());
        for (metadata, reason, text) in [
            (html, Reason::WrongType, "wrong type: text/html"),
            (metadata(200), Reason::WrongType, "wrong type: none"),
            (metadata(200), Reason::TooLarge, "too large"),
        ] {
            let outcome = Outcome::RequestFailure(metadata, reason);
            assert_eq!(from_outcome(outcome, "w"), Robots::Banned(text.into()));
        }
        let url = Url::parse("http://a.com/").unwrap();
        let error = NetworkError { url, kind: NetworkKind::Timeout };
        assert_eq!(from_outcome(Outcome::NetworkError(error), "w"), Robots::Unavailable);
    }
}
