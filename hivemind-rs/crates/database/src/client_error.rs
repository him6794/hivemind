//! What a client is told about an error.

use std::error::Error;

/// Logs the text and returns what a client gets in its place: a reference that finds the text in the log.
pub fn withheld(what: &str, text: &str) -> String {
    let reference = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
    tracing::error!(%reference, what, error = text, "internal error");
    format!("Nodepool could not complete the request. Try again later (reference {reference})")
}

/// The text of an error for a client. Errors of the database or of another service are withheld.
pub fn client_text(what: &str, error: &anyhow::Error) -> String {
    client_text_without(what, error, |_| false)
}

/// Like [`client_text`], and also withholds errors with a cause for which `is_internal` holds.
pub fn client_text_without(
    what: &str,
    error: &anyhow::Error,
    is_internal: impl Fn(&(dyn Error + 'static)) -> bool,
) -> String {
    let internal = error.chain().any(|cause| {
        cause.is::<sqlx::Error>() || cause.is::<std::io::Error>() || is_internal(cause)
    });
    if internal {
        withheld(what, &format!("{error:#}"))
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn a_database_error_is_withheld_and_a_refusal_is_not() {
        let database: anyhow::Result<()> = Err(sqlx::Error::Protocol("secret table".into()).into());
        let nested = database.context("could not save secret").unwrap_err();
        let text = client_text("saving", &nested);
        assert!(text.contains("reference") && !text.contains("secret"));
        assert_eq!(
            client_text("saving", &anyhow::anyhow!("the task is over")),
            "the task is over"
        );
        assert!(client_text_without("x", &anyhow::anyhow!("a"), |_| true).contains("reference"));
    }
}
