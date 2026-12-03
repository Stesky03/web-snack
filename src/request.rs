use std::time::{Duration, Instant, SystemTime};

use reqwest::{
    Client, Response,
    header::{CONTENT_TYPE, LOCATION},
    redirect::Policy,
};
use url::Url;

use crate::{content::Content, metadata::Metadata, parameters::Parameters};

const MAX_REDIRECTS: usize = 5;

/// What is being requested: decides the accepted `Content-Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Page,
    Robots,
}

#[derive(Debug)]
pub enum Outcome {
    /// 2xx, accepted type, body within the limit.
    Ok(Content, Metadata),
    /// A response arrived but is not usable.
    RequestFailure(Metadata, Reason),
    /// No complete response.
    NetworkError(NetworkError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Status,
    WrongType,
    TooLarge,
}

#[derive(Debug)]
pub struct NetworkError {
    pub url: Url,
    pub kind: NetworkKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkKind {
    Timeout,
    Connect,
    Other,
}

/// The HTTP client of one worker. Redirects are not followed, they become new
/// links. Only robots.txt is followed, on its own host: otherwise a site moving
/// from http to https would look like a site that moved elsewhere.
pub fn client(parameters: &Parameters) -> reqwest::Result<Client> {
    let redirects = Policy::custom(|attempt| {
        let first = &attempt.previous()[0];
        if first.path() != "/robots.txt" || first.host() != attempt.url().host() {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    });
    Client::builder()
        .user_agent(&parameters.user_agent)
        .timeout(Duration::from_millis(parameters.timeout_ms))
        .redirect(redirects)
        .build()
}

pub async fn fetch(client: &Client, url: Url, kind: Kind, max_body_bytes: u64) -> Outcome {
    let start = Instant::now();
    let mut response = match client.get(url.clone()).send().await {
        Ok(response) => response,
        Err(error) => return network_error(url, &error),
    };
    let mut metadata = Metadata {
        url,
        final_url: final_url(&response),
        status: response.status().as_u16(),
        content_type: header(&response, CONTENT_TYPE.as_str()),
        bytes: 0,
        elapsed: start.elapsed(),
        fetched_at: SystemTime::now(),
    };

    if !response.status().is_success() {
        return Outcome::RequestFailure(metadata, Reason::Status);
    }
    if !accepts(kind, metadata.content_type.as_deref()) {
        return Outcome::RequestFailure(metadata, Reason::WrongType);
    }
    if response.content_length().is_some_and(|n| n > max_body_bytes) {
        return Outcome::RequestFailure(metadata, Reason::TooLarge);
    }

    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                metadata.bytes += chunk.len() as u64;
                if metadata.bytes > max_body_bytes {
                    metadata.elapsed = start.elapsed();
                    return Outcome::RequestFailure(metadata, Reason::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => return network_error(metadata.url, &error),
        }
    }
    metadata.elapsed = start.elapsed();
    let html = String::from_utf8_lossy(&body).into_owned();
    Outcome::Ok(Content { html }, metadata)
}

fn accepts(kind: Kind, content_type: Option<&str>) -> bool {
    let expected = match kind {
        Kind::Page => "text/html",
        Kind::Robots => "text/plain",
    };
    let mime = content_type.and_then(|value| value.split(';').next());
    mime.is_some_and(|mime| mime.trim().eq_ignore_ascii_case(expected))
}

fn header(response: &Response, name: &str) -> Option<String> {
    let value = response.headers().get(name)?;
    Some(value.to_str().ok()?.to_owned())
}

/// For a redirect that was not followed, the address it points to.
fn final_url(response: &Response) -> Url {
    let target = response
        .status()
        .is_redirection()
        .then(|| header(response, LOCATION.as_str()))
        .flatten()
        .and_then(|location| response.url().join(&location).ok());
    target.unwrap_or_else(|| response.url().clone())
}

fn network_error(url: Url, error: &reqwest::Error) -> Outcome {
    let kind = if error.is_timeout() {
        NetworkKind::Timeout
    } else if error.is_connect() {
        NetworkKind::Connect
    } else {
        NetworkKind::Other
    };
    Outcome::NetworkError(NetworkError { url, kind })
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    use super::*;

    /// Sends `reply` to one local connection and fetches it with a 10-byte limit.
    async fn get(kind: Kind, reply: &'static str) -> Outcome {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 2048]);
            let _ = stream.write_all(reply.as_bytes());
            if reply.is_empty() {
                thread::sleep(Duration::from_secs(2));
            }
        });
        let parameters = crate::parameters::tests::small();
        let path = if kind == Kind::Robots { "robots.txt" } else { "" };
        let url = Url::parse(&format!("http://{address}/{path}")).unwrap();
        let client = client(&parameters).unwrap();
        fetch(&client, url, kind, parameters.max_body_bytes).await
    }

    #[tokio::test]
    async fn ok_at_the_limit() {
        let reply = "HTTP/1.1 200 OK\r\nContent-Type: Text/HTML; charset=utf-8\r\nConnection: close\r\n\r\n0123456789";
        let Outcome::Ok(content, metadata) = get(Kind::Page, reply).await else {
            panic!()
        };
        assert_eq!(content.html, "0123456789");
        assert_eq!((metadata.status, metadata.bytes), (200, 10));
    }

    #[tokio::test]
    async fn robots_needs_plain_text() {
        let plain = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nhi";
        assert!(matches!(get(Kind::Robots, plain).await, Outcome::Ok(..)));
        let outcome = get(Kind::Page, plain).await;
        assert!(matches!(outcome, Outcome::RequestFailure(_, Reason::WrongType)));
    }

    #[tokio::test]
    async fn too_large_with_and_without_length() {
        for reply in [
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 11\r\n\r\n0123456789a",
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n0123456789a",
        ] {
            let outcome = get(Kind::Page, reply).await;
            assert!(matches!(outcome, Outcome::RequestFailure(_, Reason::TooLarge)));
        }
    }

    #[tokio::test]
    async fn bad_status_keeps_metadata() {
        let reply = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        let Outcome::RequestFailure(metadata, Reason::Status) = get(Kind::Page, reply).await else {
            panic!()
        };
        assert_eq!(metadata.status, 404);
    }

    #[tokio::test]
    async fn redirect_to_another_host_is_not_followed() {
        let reply = "HTTP/1.1 301 Moved\r\nLocation: https://example.com/a\r\nContent-Length: 0\r\n\r\n";
        let Outcome::RequestFailure(metadata, Reason::Status) = get(Kind::Page, reply).await else {
            panic!()
        };
        assert_eq!(metadata.final_url.as_str(), "https://example.com/a");
    }

    #[tokio::test]
    async fn only_robots_follows_a_redirect_on_the_same_host() {
        let reply = "HTTP/1.1 301 Moved\r\nLocation: /a\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let Outcome::RequestFailure(metadata, Reason::Status) = get(Kind::Page, reply).await else {
            panic!()
        };
        assert_eq!(metadata.final_url.path(), "/a");
        // Followed: the server answers once, so the second request fails.
        let outcome = get(Kind::Robots, reply).await;
        assert!(matches!(outcome, Outcome::NetworkError(_)));
    }

    #[tokio::test]
    async fn timeout_and_broken_body() {
        let Outcome::NetworkError(error) = get(Kind::Page, "").await else {
            panic!()
        };
        assert_eq!(error.kind, NetworkKind::Timeout);
        let cut = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 9\r\n\r\nabc";
        assert!(matches!(get(Kind::Page, cut).await, Outcome::NetworkError(_)));
    }
}
