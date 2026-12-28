//! What the usage readers share: one bounded request, and the address it goes
//! to. Nothing here can put a URL, a token or a response body into an error.

use std::time::Duration;

/// Per-call ceiling on every usage request. Deliberately short — these are
/// interactive operator actions.
pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a usage request brought no document.
pub(super) enum NoBody {
    /// Transport failure, reduced to a CLASS: `reqwest::Error`'s own `Display`
    /// can carry the request URL.
    Transport(&'static str),
    Status(http::StatusCode),
}

/// Send `request` and return the body of a successful answer.
pub(super) async fn read(request: reqwest::RequestBuilder) -> Result<bytes::Bytes, NoBody> {
    let response = request
        .timeout(CONTROL_TIMEOUT)
        .send()
        .await
        .map_err(class)?;
    let status = response.status();
    if !status.is_success() {
        return Err(NoBody::Status(status));
    }
    response.bytes().await.map_err(class)
}

fn class(err: reqwest::Error) -> NoBody {
    NoBody::Transport(if err.is_timeout() {
        "upstream request timed out"
    } else if err.is_connect() {
        "could not connect to the upstream"
    } else if err.is_body() || err.is_decode() {
        "upstream response could not be read"
    } else {
        "upstream request failed"
    })
}

/// A configured upstream as `(scheme and authority, path)`.
///
/// Refuses (rather than guesses) a non-HTTP scheme, userinfo in the authority,
/// a query or fragment and an empty authority, so a caller never falls back to
/// the production address: a mock upstream stays a mock.
pub(super) fn split_upstream(upstream: &str) -> Result<(&str, &str), &'static str> {
    let raw = upstream.trim();
    if raw.contains(['?', '#']) {
        return Err("query or fragment present");
    }
    let (_, rest) = raw
        .split_once("://")
        .filter(|(scheme, _)| matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https"))
        .ok_or("not an http(s) url")?;
    let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err("empty authority");
    }
    if authority.contains('@') {
        return Err("credentials in the url");
    }
    Ok(raw.split_at(raw.len() - rest.len() + authority.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upstream_is_split_or_refused_with_the_reason() {
        for (upstream, parts) in [
            (
                " HTTPS://host.test:8443/a/b/ ",
                ("HTTPS://host.test:8443", "/a/b/"),
            ),
            ("http://127.0.0.1:1", ("http://127.0.0.1:1", "")),
        ] {
            assert_eq!(split_upstream(upstream), Ok(parts));
        }
        for (upstream, why) in [
            (
                "https://host.test/?next=/codex",
                "query or fragment present",
            ),
            ("https://host.test/#/codex", "query or fragment present"),
            ("ftp://host.test/codex", "not an http(s) url"),
            ("https:///codex", "empty authority"),
            ("https://user:pw@host.test/codex", "credentials in the url"),
        ] {
            assert_eq!(split_upstream(upstream), Err(why), "{upstream}");
        }
    }

    #[tokio::test]
    async fn only_a_successful_answer_is_a_document() {
        let answers = axum::Router::new()
            .route("/ok", axum::routing::get(|| async { "{}" }))
            .fallback(|| async { (http::StatusCode::FORBIDDEN, "{}") });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, answers).await });

        let client = reqwest::Client::new();
        let body = read(client.get(format!("{url}/ok"))).await;
        assert!(matches!(body, Ok(body) if &body[..] == b"{}"));
        // A document next to an error status is not a reading.
        let refused = read(client.get(url)).await;
        assert!(matches!(refused, Err(NoBody::Status(status)) if status == 403));
    }

    #[tokio::test]
    async fn a_failed_request_names_its_class_and_not_its_address() {
        // An answer that breaks off before the length it announced.
        let breaks_off = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cut = breaks_off.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (mut stream, _) = breaks_off.accept().await.unwrap();
            let _ = stream.read(&mut [0; 1024]).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{}")
                .await;
        });
        // A port nobody listens on any more.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refused = closed.local_addr().unwrap().to_string();
        drop(closed);
        for (address, class) in [
            (refused, "could not connect to the upstream"),
            (cut, "upstream response could not be read"),
        ] {
            let request = reqwest::Client::new().get(format!("http://{address}/secret"));
            let failed = read(request).await;
            assert!(
                matches!(failed, Err(NoBody::Transport(why)) if why == class),
                "{class}"
            );
        }
    }
}
