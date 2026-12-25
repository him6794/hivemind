//! Refuses requests that another website makes a browser send to this machine.
//!
//! The local API trusts its caller in places: after a browser sign-in, `/api/auth/status` hands the account token
//! to the page that asks. CORS keeps other sites from reading answers, with two gaps. A site can point its own name
//! at 127.0.0.1 (DNS rebinding), which makes it the same origin as this server. And a site can send a request
//! without reading the answer, which would use up the token.

use axum::{
    extract::{Request, State},
    http::{header, uri::Authority, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use std::{net::IpAddr, sync::Arc};

/// Host names a public DNS server never answers for, so no website can use them.
const PRIVATE_SUFFIXES: [&str; 4] = [".localhost", ".local", ".internal", ".home.arpa"];
/// The website sends the browser here at the end of a sign-in.
const SIGN_IN_CALLBACK: &str = "/api/auth/callback";

#[derive(Clone)]
pub(crate) struct LocalRequests {
    hosts: Arc<[String]>,
    origins: Arc<[String]>,
}

impl LocalRequests {
    /// `origins` may call this server from a browser. `hosts` is a comma-separated list of further names this
    /// server is reached by, for example behind a reverse proxy.
    pub(crate) fn new(origins: &[String], hosts: &str) -> Self {
        let named = hosts
            .split(',')
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty());
        let of_origins = origins.iter().filter_map(|origin| {
            let (_, authority) = origin.split_once("://")?;
            Some(host_of(authority.trim_end_matches('/'))?.to_ascii_lowercase())
        });
        Self {
            hosts: named.chain(of_origins).collect(),
            origins: origins.into(),
        }
    }

    fn knows_host(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let literal = host.trim_start_matches('[').trim_end_matches(']');
        literal.parse::<IpAddr>().is_ok()
            // A name without a dot is a machine or container of the local network.
            || (!host.is_empty() && !host.contains('.'))
            || PRIVATE_SUFFIXES.iter().any(|suffix| host.ends_with(suffix))
            || self.hosts.contains(&host)
    }

    fn refusal(&self, headers: &HeaderMap, uri_host: Option<&str>, path: &str) -> Option<String> {
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        // Browsers always name the host. Other programs that do not are no danger here.
        let host = match headers.get(header::HOST) {
            Some(value) => value.to_str().ok().and_then(host_of),
            None => Some(uri_host.unwrap_or("localhost")),
        };
        if !host.is_some_and(|host| self.knows_host(host)) {
            return Some(format!(
                "This address is not allowed. Open the page by IP address or localhost, or add \"{}\" to \
                 HIVEMIND_ALLOWED_HOSTS",
                host.unwrap_or("the host name")
            ));
        }
        let known_origin = header("origin")
            .is_some_and(|origin| self.origins.iter().any(|allowed| allowed == origin));
        let is_page = header("sec-fetch-mode") == Some("navigate")
            && (!path.starts_with("/api/") || path == SIGN_IN_CALLBACK);
        (header("sec-fetch-site") == Some("cross-site") && !known_origin && !is_page)
            .then(|| "Requests from other websites are not allowed".to_owned())
    }
}

/// The host of `host[:port]`.
fn host_of(authority: &str) -> Option<&str> {
    let parsed = authority.parse::<Authority>().ok()?;
    let length = parsed.host().len();
    // `host()` borrows from the parsed copy. Without user information it is the start of the input.
    (!authority.contains('@')).then(|| &authority[..length])
}

pub(crate) async fn guard(
    State(rules): State<LocalRequests>,
    request: Request,
    next: Next,
) -> Response {
    match rules.refusal(
        request.headers(),
        request.uri().host(),
        request.uri().path(),
    ) {
        None => next.run(request).await,
        Some(message) => {
            tracing::warn!(path = request.uri().path(), %message, "refused a request to the local API");
            (
                StatusCode::FORBIDDEN,
                [(header::CACHE_CONTROL, "no-store")],
                Json(serde_json::json!({ "success": false, "message": message })),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(path: &str, headers: &[(&'static str, &str)]) -> bool {
        let rules = LocalRequests::new(
            &[
                "https://ui.example.com".to_owned(),
                "http://localhost:5173".to_owned(),
            ],
            "hive.example.org, Proxy.Example.net",
        );
        let headers: HeaderMap = headers
            .iter()
            .map(|(name, value)| ((*name).parse().unwrap(), value.parse().unwrap()))
            .collect::<HeaderMap>();
        rules.refusal(&headers, None, path).is_some()
    }

    #[test]
    fn a_public_name_pointed_at_this_machine_is_refused() {
        for host in [
            "127.0.0.1:18080",
            "[::1]:8082",
            "192.168.1.5",
            "localhost:8082",
            "LOCALHOST",
            "master:8082",
            "pc.local:8082",
            "hive.example.org",
            "proxy.example.net:443",
            "ui.example.com",
        ] {
            assert!(!refused("/api/auth/status", &[("host", host)]), "{host}");
        }
        for host in [
            "evil.example:18080",
            "127.0.0.1.evil.example",
            "localhost.evil.example",
            "evil.example.",
            "x@127.0.0.1",
            "",
        ] {
            assert!(refused("/api/auth/status", &[("host", host)]), "{host}");
        }
        assert!(!refused("/api/auth/status", &[]));
    }

    #[test]
    fn another_website_can_open_pages_but_not_call_the_api() {
        let cross = |mode| {
            [
                ("host", "127.0.0.1:18080"),
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", mode),
            ]
        };
        assert!(refused("/api/auth/status", &cross("no-cors")));
        assert!(refused("/api/auth/status", &cross("navigate")));
        assert!(!refused("/", &cross("navigate")));
        assert!(!refused("/api/auth/callback", &cross("navigate")));

        let mut allowed = cross("cors").to_vec();
        allowed.push(("origin", "https://ui.example.com"));
        assert!(!refused("/api/balance", &allowed));
        allowed.last_mut().unwrap().1 = "https://evil.example";
        assert!(refused("/api/balance", &allowed));
        assert!(!refused(
            "/api/balance",
            &[
                ("host", "127.0.0.1:8082"),
                ("sec-fetch-site", "same-origin")
            ]
        ));
    }
}
