//! One token refresh, sent again while the failure can still pass. Every
//! provider's token endpoint follows the same rule:
//! - a network error or a 5xx is sent again, at most twice;
//! - an answer that says the refresh token is dead is
//!   [`AuthError::RefreshPermanent`]: only a new login helps;
//! - any other refusal is [`AuthError::TokenEndpoint`].

use std::time::Duration;

use http::StatusCode;

use super::AuthError;

/// The wait before each further attempt.
const RETRY_AFTER: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];

/// Send `request` and return the body of the endpoint's answer. `dead` reads
/// a refusal: does it name the refresh token itself?
pub(super) async fn send(
    request: impl Fn() -> reqwest::RequestBuilder,
    dead: impl Fn(StatusCode, &str) -> bool,
) -> Result<String, AuthError> {
    let mut waits = RETRY_AFTER.iter();
    loop {
        let failure = match request().send().await {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return response
                        .text()
                        .await
                        .map_err(|err| AuthError::Network(err.to_string()));
                }
                let body = response.text().await.unwrap_or_default();
                if dead(status, &body) {
                    return Err(AuthError::RefreshPermanent { status, body });
                }
                let refused = AuthError::TokenEndpoint { status, body };
                if !status.is_server_error() {
                    return Err(refused);
                }
                refused
            }
            Err(err) => AuthError::Network(err.to_string()),
        };
        match waits.next() {
            Some(wait) => {
                drop(failure); // it can hold a whole error page
                tokio::time::sleep(*wait).await;
            }
            None => return Err(failure),
        }
    }
}

/// A 401 or an `invalid_grant` body: the refresh token is dead.
pub(super) fn is_dead(status: StatusCode, body: &str) -> bool {
    status == StatusCode::UNAUTHORIZED || body.contains("invalid_grant")
}

/// A form-encoded POST to a token endpoint. `reqwest`'s own `.form()` sits
/// behind a cargo feature this crate does not enable.
pub(super) fn form(client: &reqwest::Client, url: &str, body: &str) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header(http::header::ACCEPT, "application/json")
        .header(
            http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body.to_owned())
}
