//! Pending state for browser sign-in, shared by the Worker and the Master app.
//!
//! The app's control API holds at most one authorization attempt. The attempt keeps
//! the random `state` and PKCE verifier from `/api/auth/start` until the
//! browser returns to the loopback callback or the attempt expires. The slot
//! also keeps the outcome until the app's UI reads it. An authorized token is
//! handed over once, after which the slot is idle again.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::WebAuthorization;

/// How long an authorization attempt stays valid after it starts.
pub const WEB_AUTH_TTL: Duration = Duration::from_secs(300);

/// The website page that authorizes the Worker app.
pub const AUTHORIZE_WORKER_PAGE: &str = "authorize-worker";
/// The website page that authorizes the Master app.
pub const AUTHORIZE_MASTER_PAGE: &str = "authorize-master";

pub const WEB_AUTH_CANCELLED_MESSAGE: &str = "Browser authorization was cancelled.";
pub const WEB_AUTH_TIMED_OUT_MESSAGE: &str = "Browser authorization timed out. Please try again.";
pub const WEB_AUTH_FAILED_MESSAGE: &str =
    "Browser authorization could not be completed. Please try again.";

/// The outcome the app's UI reads from `/api/auth/status`.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum WebAuthStatus {
    #[default]
    Idle,
    Pending,
    Authorized {
        token: String,
        username: String,
    },
    Failed {
        message: String,
    },
}

impl std::fmt::Debug for WebAuthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::Pending => f.write_str("Pending"),
            Self::Authorized { username, .. } => f
                .debug_struct("Authorized")
                .field("username", username)
                .field("token", &"<redacted>")
                .finish(),
            Self::Failed { message } => f.debug_struct("Failed").field("message", message).finish(),
        }
    }
}

/// An attempt that has started and has not yet received its callback.
struct PendingAttempt {
    attempt_id: u64,
    state: String,
    code_verifier: String,
    started_at: Instant,
}

/// A callback whose state matched. Its code still has to be exchanged.
pub struct PendingExchange {
    pub attempt_id: u64,
    pub code: String,
    pub code_verifier: String,
}

/// What a browser callback did to the slot.
pub enum CallbackDecision {
    /// No pending attempt has this state. The slot is unchanged.
    NoMatch,
    /// The matching attempt ended as failed. `message` is the status text.
    Failed { message: &'static str },
    /// The matching attempt is consumed. The caller exchanges the code and
    /// then reports the result through `WebAuthSlot::finish_exchange`.
    Exchange(PendingExchange),
}

/// The app's single browser sign-in attempt and its outcome.
#[derive(Default)]
pub struct WebAuthSlot {
    pending: Option<PendingAttempt>,
    status: WebAuthStatus,
    latest_attempt_id: u64,
    status_key: String,
}

impl WebAuthSlot {
    /// Starts a new attempt. It replaces any pending attempt and any outcome
    /// the UI has not read yet.
    pub fn begin(&mut self, now: Instant, state: String, code_verifier: String) {
        self.latest_attempt_id = self.latest_attempt_id.wrapping_add(1);
        self.pending = Some(PendingAttempt {
            attempt_id: self.latest_attempt_id,
            state,
            code_verifier,
            started_at: now,
        });
        self.status = WebAuthStatus::Pending;
        self.status_key = crate::web_auth_random_token(32);
    }

    /// The secret that reads the outcome of the latest attempt. Only the page that started the attempt gets it:
    /// the app may be reachable from other machines, and the outcome holds an account token.
    pub fn status_key(&self) -> &str {
        &self.status_key
    }

    /// Applies a browser callback.
    ///
    /// A `returned_state` that does not match the pending attempt leaves that
    /// attempt in place, so a forged or stale callback cannot end a live
    /// sign-in. A matching callback consumes the attempt whatever its outcome.
    pub fn accept_callback(
        &mut self,
        now: Instant,
        returned_state: &str,
        code: Option<&str>,
        error_reported: bool,
    ) -> CallbackDecision {
        let matched = self.pending.as_ref().is_some_and(|pending| {
            constant_time_eq(pending.state.as_bytes(), returned_state.as_bytes())
        });
        if !matched {
            return CallbackDecision::NoMatch;
        }
        let Some(pending) = self.pending.take() else {
            return CallbackDecision::NoMatch;
        };
        if error_reported {
            return self.fail(WEB_AUTH_CANCELLED_MESSAGE);
        }
        if is_expired(pending.started_at, now) {
            return self.fail(WEB_AUTH_TIMED_OUT_MESSAGE);
        }
        match code {
            // The status stays Pending until finish_exchange records the result.
            Some(code) => CallbackDecision::Exchange(PendingExchange {
                attempt_id: pending.attempt_id,
                code: code.to_owned(),
                code_verifier: pending.code_verifier,
            }),
            None => self.fail(WEB_AUTH_FAILED_MESSAGE),
        }
    }

    /// Records the result of an exchange started by `accept_callback`.
    ///
    /// A result for an attempt that has since been replaced is discarded.
    /// Returns whether the result was applied.
    pub fn finish_exchange(
        &mut self,
        attempt_id: u64,
        authorization: Option<WebAuthorization>,
    ) -> bool {
        if attempt_id != self.latest_attempt_id {
            return false;
        }
        self.status = match authorization {
            Some(WebAuthorization { token, username }) => {
                WebAuthStatus::Authorized { token, username }
            }
            None => WebAuthStatus::Failed {
                message: WEB_AUTH_FAILED_MESSAGE.to_owned(),
            },
        };
        true
    }

    /// Returns the outcome for the UI.
    ///
    /// A pending attempt older than the TTL becomes Failed here. An authorized
    /// outcome is returned once, and the slot then goes back to Idle.
    ///
    /// A caller without the key of the latest attempt sees an idle slot and changes nothing.
    pub fn poll_status(&mut self, now: Instant, key: &str) -> WebAuthStatus {
        if key.is_empty() || !constant_time_eq(self.status_key.as_bytes(), key.as_bytes()) {
            return WebAuthStatus::Idle;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| is_expired(pending.started_at, now))
        {
            self.pending = None;
            self.status = WebAuthStatus::Failed {
                message: WEB_AUTH_TIMED_OUT_MESSAGE.to_owned(),
            };
        }
        if matches!(self.status, WebAuthStatus::Authorized { .. }) {
            return std::mem::take(&mut self.status);
        }
        self.status.clone()
    }

    fn fail(&mut self, message: &'static str) -> CallbackDecision {
        self.status = WebAuthStatus::Failed {
            message: message.to_owned(),
        };
        CallbackDecision::Failed { message }
    }
}

/// Reads the callback port from a bind address, such as `127.0.0.1:18080`.
pub fn control_callback_port(bind_addr: &str) -> Option<u16> {
    let (_, port) = bind_addr.trim().rsplit_once(':')?;
    port.parse::<u16>().ok().filter(|port| *port != 0)
}

/// The loopback redirect URI. The host is always 127.0.0.1, whatever address
/// the app binds to.
pub fn loopback_redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}/api/auth/callback")
}

/// Builds the website page that asks the user to authorize this app. `page` is
/// one of the website's authorize routes, such as `AUTHORIZE_MASTER_PAGE`.
pub fn authorize_url(
    website_base: &str,
    page: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    format!(
        "{website_base}/{page}?redirect_uri={}&state={}&code_challenge={}",
        percent_encode(redirect_uri),
        percent_encode(state),
        percent_encode(code_challenge),
    )
}

/// The HTML page the browser sees after the callback. `app_name` is the page
/// title, such as "Hivemind Master". Both values are escaped.
pub fn callback_page_html(app_name: &str, message: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"zh-Hant\">\n<head><meta charset=\"utf-8\"><title>{}</title></head>\n<body><p>{}</p></body>\n</html>\n",
        html_escape(app_name),
        html_escape(message)
    )
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set.
pub fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            // Writing to a String cannot fail.
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn html_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn is_expired(started_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(started_at) > WEB_AUTH_TTL
}

/// Compares every byte even after a mismatch, so timing does not reveal how
/// much of the state matched.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll(slot: &mut WebAuthSlot, now: Instant) -> WebAuthStatus {
        let key = slot.status_key().to_owned();
        slot.poll_status(now, &key)
    }

    #[test]
    fn only_the_page_that_started_the_attempt_reads_its_token() {
        let now = Instant::now();
        let mut slot = WebAuthSlot::default();
        assert_eq!(slot.poll_status(now, ""), WebAuthStatus::Idle);
        slot.begin(now, "first".into(), "verifier".into());
        let replaced = slot.status_key().to_owned();
        slot.begin(now, "second".into(), "verifier".into());
        let authorization = WebAuthorization {
            token: "account-token".into(),
            username: "alice".into(),
        };
        assert!(slot.finish_exchange(2, Some(authorization)));
        for key in ["", "guess", replaced.as_str()] {
            assert_eq!(slot.poll_status(now, key), WebAuthStatus::Idle);
        }
        assert!(matches!(
            poll(&mut slot, now),
            WebAuthStatus::Authorized { .. }
        ));
    }

    const STATE: &str = "state-under-test";
    const VERIFIER: &str = "verifier-under-test";

    fn slot_with_attempt(now: Instant) -> WebAuthSlot {
        let mut slot = WebAuthSlot::default();
        slot.begin(now, STATE.into(), VERIFIER.into());
        slot
    }

    #[test]
    fn authorize_url_percent_encodes_redirect_and_carries_state_and_challenge() {
        let redirect = loopback_redirect_uri(18080);
        assert_eq!(redirect, "http://127.0.0.1:18080/api/auth/callback");
        let url = authorize_url(
            "https://hivemind.justin0711.com",
            AUTHORIZE_WORKER_PAGE,
            &redirect,
            "STATE_1",
            "CHALLENGE_1",
        );
        assert_eq!(
            url,
            "https://hivemind.justin0711.com/authorize-worker?redirect_uri=http%3A%2F%2F127.0.0.1%3A18080%2Fapi%2Fauth%2Fcallback&state=STATE_1&code_challenge=CHALLENGE_1"
        );
    }

    #[test]
    fn authorize_url_for_the_master_names_the_master_page() {
        let url = authorize_url(
            "https://hivemind.justin0711.com",
            AUTHORIZE_MASTER_PAGE,
            &loopback_redirect_uri(8082),
            "STATE_1",
            "CHALLENGE_1",
        );
        assert!(url.starts_with(
            "https://hivemind.justin0711.com/authorize-master?redirect_uri=http%3A%2F%2F127.0.0.1%3A8082%2Fapi%2Fauth%2Fcallback&"
        ));
    }

    #[test]
    fn callback_page_escapes_the_app_name_and_the_message() {
        let page = callback_page_html("Hivemind Master", "<b>\"done\"</b>");
        assert!(page.contains("<title>Hivemind Master</title>"));
        assert!(page.contains("<p>&lt;b&gt;&quot;done&quot;&lt;/b&gt;</p>"));
        assert!(!page.contains("<b>"));
    }

    #[test]
    fn percent_encode_keeps_unreserved_characters_and_encodes_the_rest() {
        assert_eq!(percent_encode("aZ09-._~"), "aZ09-._~");
        assert_eq!(percent_encode(":/?#&= "), "%3A%2F%3F%23%26%3D%20");
    }

    #[test]
    fn control_port_is_read_from_the_bind_address() {
        assert_eq!(control_callback_port("127.0.0.1:18080"), Some(18080));
        assert_eq!(control_callback_port(" 0.0.0.0:9000 "), Some(9000));
        assert_eq!(control_callback_port("[::1]:9001"), Some(9001));
        assert_eq!(control_callback_port("127.0.0.1"), None);
        assert_eq!(control_callback_port("127.0.0.1:0"), None);
        assert_eq!(control_callback_port("127.0.0.1:70000"), None);
    }

    #[test]
    fn status_after_ttl_is_failed_and_the_attempt_is_gone() {
        let started = Instant::now();
        let mut slot = slot_with_attempt(started);
        assert_eq!(
            poll(&mut slot, started + WEB_AUTH_TTL),
            WebAuthStatus::Pending
        );
        let late = started + WEB_AUTH_TTL + Duration::from_secs(1);
        assert_eq!(
            poll(&mut slot, late),
            WebAuthStatus::Failed {
                message: WEB_AUTH_TIMED_OUT_MESSAGE.into()
            }
        );
        assert!(matches!(
            slot.accept_callback(late, STATE, Some("code"), false),
            CallbackDecision::NoMatch
        ));
    }

    #[test]
    fn state_mismatch_does_not_consume_the_attempt() {
        let now = Instant::now();
        let mut slot = slot_with_attempt(now);
        assert!(matches!(
            slot.accept_callback(now, "forged-state", Some("code"), false),
            CallbackDecision::NoMatch
        ));
        assert_eq!(poll(&mut slot, now), WebAuthStatus::Pending);
        match slot.accept_callback(now, STATE, Some("code-1"), false) {
            CallbackDecision::Exchange(exchange) => {
                assert_eq!(exchange.attempt_id, 1);
                assert_eq!(exchange.code, "code-1");
                assert_eq!(exchange.code_verifier, VERIFIER);
            }
            _ => panic!("the matching callback should start the exchange"),
        }
    }

    #[test]
    fn pending_attempt_is_single_use() {
        let now = Instant::now();
        let mut slot = slot_with_attempt(now);
        assert!(matches!(
            slot.accept_callback(now, STATE, Some("code"), false),
            CallbackDecision::Exchange(_)
        ));
        assert!(matches!(
            slot.accept_callback(now, STATE, Some("code"), false),
            CallbackDecision::NoMatch
        ));
    }

    #[test]
    fn authorized_outcome_is_returned_once_and_then_the_slot_is_idle() {
        let now = Instant::now();
        let mut slot = slot_with_attempt(now);
        let CallbackDecision::Exchange(exchange) =
            slot.accept_callback(now, STATE, Some("code"), false)
        else {
            panic!("the matching callback should start the exchange");
        };
        assert!(slot.finish_exchange(
            exchange.attempt_id,
            Some(WebAuthorization {
                token: "account-token-value".into(),
                username: "alice".into(),
            }),
        ));
        assert_eq!(
            poll(&mut slot, now),
            WebAuthStatus::Authorized {
                token: "account-token-value".into(),
                username: "alice".into(),
            }
        );
        assert_eq!(poll(&mut slot, now), WebAuthStatus::Idle);
    }

    #[test]
    fn cancelled_callback_fails_the_attempt_and_consumes_it() {
        let now = Instant::now();
        let mut slot = slot_with_attempt(now);
        assert!(matches!(
            slot.accept_callback(now, STATE, None, true),
            CallbackDecision::Failed { message } if message == WEB_AUTH_CANCELLED_MESSAGE
        ));
        assert_eq!(
            poll(&mut slot, now),
            WebAuthStatus::Failed {
                message: WEB_AUTH_CANCELLED_MESSAGE.into()
            }
        );
        assert!(matches!(
            slot.accept_callback(now, STATE, Some("code"), false),
            CallbackDecision::NoMatch
        ));
    }

    #[test]
    fn callback_without_a_code_fails_the_attempt() {
        let now = Instant::now();
        let mut slot = slot_with_attempt(now);
        assert!(matches!(
            slot.accept_callback(now, STATE, None, false),
            CallbackDecision::Failed { message } if message == WEB_AUTH_FAILED_MESSAGE
        ));
        assert_eq!(
            poll(&mut slot, now),
            WebAuthStatus::Failed {
                message: WEB_AUTH_FAILED_MESSAGE.into()
            }
        );
    }

    #[test]
    fn expired_callback_fails_with_the_timeout_message() {
        let started = Instant::now();
        let mut slot = slot_with_attempt(started);
        let late = started + WEB_AUTH_TTL + Duration::from_secs(1);
        assert!(matches!(
            slot.accept_callback(late, STATE, Some("code"), false),
            CallbackDecision::Failed { message } if message == WEB_AUTH_TIMED_OUT_MESSAGE
        ));
        assert_eq!(
            poll(&mut slot, late),
            WebAuthStatus::Failed {
                message: WEB_AUTH_TIMED_OUT_MESSAGE.into()
            }
        );
    }

    #[test]
    fn exchange_result_for_a_replaced_attempt_is_discarded() {
        let now = Instant::now();
        let mut slot = slot_with_attempt(now);
        let CallbackDecision::Exchange(old) = slot.accept_callback(now, STATE, Some("code"), false)
        else {
            panic!("the matching callback should start the exchange");
        };
        slot.begin(now, "new-state".into(), "new-verifier".into());
        assert!(!slot.finish_exchange(
            old.attempt_id,
            Some(WebAuthorization {
                token: "stale-token".into(),
                username: "stale-user".into(),
            }),
        ));
        assert_eq!(poll(&mut slot, now), WebAuthStatus::Pending);
        assert!(matches!(
            slot.accept_callback(now, "new-state", Some("code"), false),
            CallbackDecision::Exchange(_)
        ));
    }

    #[test]
    fn constant_time_eq_compares_exact_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
