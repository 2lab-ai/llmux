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
    let lower = raw.to_ascii_lowercase();
    let scheme = if lower.starts_with("https://") {
        8
    } else if lower.starts_with("http://") {
        7
    } else {
        return Err("not an http(s) url");
    };
    let path = raw[scheme..].find('/').map_or(raw.len(), |at| scheme + at);
    let authority = &raw[scheme..path];
    if authority.is_empty() {
        return Err("empty authority");
    }
    if authority.contains('@') {
        return Err("credentials in the url");
    }
    Ok(raw.split_at(path))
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

    /// A server that answers every request with `status` and `body`.
    async fn answering(status: u16, body: &'static str) -> String {
        let answer = move || async move { (http::StatusCode::from_u16(status).unwrap(), body) };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(
            async move { axum::serve(listener, axum::Router::new().fallback(answer)).await },
        );
        url
    }

    #[tokio::test]
    async fn only_a_successful_answer_is_a_document() {
        let client = reqwest::Client::new();
        let body = read(client.get(answering(200, "{}").await)).await;
        assert!(matches!(body, Ok(body) if &body[..] == b"{}"));
        // A document next to an error status is not a reading.
        let refused = read(client.get(answering(403, "{}").await)).await;
        assert!(matches!(refused, Err(NoBody::Status(status)) if status == 403));
    }

    #[tokio::test]
    async fn a_failed_request_names_its_class_and_not_its_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}/secret", listener.local_addr().unwrap());
        drop(listener);
        let failed = read(reqwest::Client::new().get(closed)).await;
        assert!(matches!(
            failed,
            Err(NoBody::Transport("could not connect to the upstream"))
        ));
    }
}
