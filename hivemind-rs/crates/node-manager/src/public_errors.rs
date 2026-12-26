//! Keeps the text of internal errors in the log of Nodepool. A database error names tables, constraints and
//! values, which are of no use to a client and of some use to an attacker.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use http_body_util::BodyExt;
use tonic::body::Body;
use tonic::codegen::http::{HeaderMap, HeaderValue, Request, Response};
use tonic::codegen::Service;
use tonic::{Code, Status};

/// Replaces the message of every internal error a gRPC server answers with.
#[derive(Clone, Copy, Default)]
pub struct PublicErrors;

impl<S> tower_layer::Layer<S> for PublicErrors {
    type Service = PublicErrorsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PublicErrorsService { inner }
    }
}

#[derive(Clone)]
pub struct PublicErrorsService<S> {
    inner: S,
}

impl<S, B> Service<Request<B>> for PublicErrorsService<S>
where
    S: Service<Request<B>, Response = Response<Body>, Error = Infallible>,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let method = request.uri().path().to_owned();
        let response = self.inner.call(request);
        Box::pin(async move {
            let mut response = response.await?;
            // A call that failed at once carries its status in the headers, a stream in the trailers.
            hide_internal_error(response.headers_mut(), &method);
            Ok(response.map(|body| {
                Body::new(body.map_frame(move |mut frame| {
                    if let Some(trailers) = frame.trailers_mut() {
                        hide_internal_error(trailers, &method);
                    }
                    frame
                }))
            }))
        })
    }
}

/// Why a token was not accepted. A database that cannot be asked says nothing about the token: a client that is
/// told its token is invalid signs out and stops its work, so it is told to try again instead.
pub fn session_status(error: anyhow::Error) -> Status {
    if error.chain().any(|cause| cause.is::<sqlx::Error>()) {
        Status::unavailable(hivemind_database::client_error::withheld(
            "checking a session",
            &format!("{error:#}"),
        ))
    } else {
        Status::unauthenticated("Invalid token")
    }
}

fn hide_internal_error(headers: &mut HeaderMap, method: &str) {
    let Some(status) = Status::from_header_map(headers) else {
        return;
    };
    if !matches!(status.code(), Code::Internal | Code::Unknown) {
        return;
    }
    let message = hivemind_database::client_error::withheld(method, status.message());
    if let Ok(message) = HeaderValue::from_str(&message) {
        headers.insert("grpc-message", message);
    }
    headers.remove("grpc-status-details-bin");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(status: Status) -> HeaderMap {
        let mut headers = HeaderMap::new();
        status.add_header(&mut headers).unwrap();
        headers
    }

    #[test]
    fn only_internal_errors_lose_their_text() {
        for code in [Code::Internal, Code::Unknown] {
            let mut sent = headers(Status::with_details(
                code,
                "relation \"users\" does not exist",
                "users".into(),
            ));
            hide_internal_error(&mut sent, "/nodepool.UserService/Login");
            let seen = Status::from_header_map(&sent).unwrap();
            assert_eq!(seen.code(), code);
            assert!(seen.message().contains("reference"), "{}", seen.message());
            assert!(!seen.message().contains("users"));
            assert!(seen.details().is_empty());
        }
        let mut sent = headers(Status::invalid_argument("max_cpt is too low"));
        hide_internal_error(&mut sent, "/x");
        assert_eq!(
            Status::from_header_map(&sent).unwrap().message(),
            "max_cpt is too low"
        );
    }

    #[test]
    fn a_database_that_cannot_be_asked_does_not_make_a_token_invalid() {
        let down = anyhow::Error::from(sqlx::Error::PoolTimedOut).context("sessions");
        assert_eq!(session_status(down).code(), Code::Unavailable);
        assert_eq!(
            session_status(anyhow::anyhow!("session has ended")).code(),
            Code::Unauthenticated
        );
    }

    #[tokio::test]
    async fn an_error_at_the_end_of_a_stream_loses_its_text_and_the_data_arrives() {
        use tonic::codegen::Bytes;
        use tower_layer::Layer;

        #[derive(Clone)]
        struct Failing;
        impl Service<Request<()>> for Failing {
            type Response = Response<Body>;
            type Error = Infallible;
            type Future = std::future::Ready<Result<Response<Body>, Infallible>>;
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, _: Request<()>) -> Self::Future {
                let body = http_body_util::Full::new(Bytes::from_static(b"data"))
                    .with_trailers(async { Some(Ok(headers(Status::internal("secret table")))) });
                std::future::ready(Ok(Response::new(Body::new(body))))
            }
        }

        let response = PublicErrors
            .layer(Failing)
            .call(Request::new(()))
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap();
        let status = Status::from_header_map(body.trailers().unwrap()).unwrap();
        assert_eq!(status.code(), Code::Internal);
        assert!(!status.message().contains("secret"));
        assert_eq!(body.to_bytes(), Bytes::from_static(b"data"));
    }
}
