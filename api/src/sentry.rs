use crate::config::Config;
use axum::{
    extract::Request,
    http::{StatusCode, Uri, header, uri::Scheme},
    middleware::Next,
    response::Response,
};
use sentry::ClientInitGuard;
use std::sync::Arc;
use tracing::warn;

pub struct Sentry;

fn strip_query(request: &mut sentry::protocol::Request) {
    request.query_string = None;
    if let Some(url) = request.url.as_mut() {
        url.set_query(None);
        url.set_fragment(None);
    }
}

fn sentry_request(request: &Request) -> sentry::protocol::Request {
    let uri = request.uri().clone();
    let mut uri_parts = uri.into_parts();
    uri_parts.scheme.get_or_insert(Scheme::HTTP);
    let url = (|| {
        if uri_parts.authority.is_none() {
            let host = request.headers().get(header::HOST)?.as_bytes();
            uri_parts.authority = Some(host.try_into().ok()?);
        }
        let uri = Uri::from_parts(uri_parts).ok()?;
        uri.to_string().parse().ok()
    })();

    let mut sentry_request = sentry::protocol::Request {
        method: Some(request.method().to_string()),
        url,
        headers: request
            .headers()
            .into_iter()
            .filter(|(_, value)| !value.is_sensitive())
            .map(|(header, value)| {
                (
                    header.to_string(),
                    value.to_str().unwrap_or_default().into(),
                )
            })
            .collect(),
        ..Default::default()
    };
    strip_query(&mut sentry_request);
    sentry_request
}

impl Sentry {
    pub fn init(config: &'static Config) -> Option<ClientInitGuard> {
        if let Some(sentry_url) = &config.sentry_url {
            return Some(sentry::init((
                sentry_url.as_str(),
                sentry::ClientOptions {
                    release: sentry::release_name!(),
                    send_default_pii: true,
                    traces_sample_rate: 0.15,
                    before_send: Some(Arc::new(|mut event| {
                        if let Some(request) = event.request.as_mut() {
                            strip_query(request);
                        }
                        Some(event)
                    })),
                    ..Default::default()
                },
            )));
        }
        warn!("Sentry integration disabled: no sentry_url configured");
        None
    }

    pub async fn capture_errors_middleware(request: Request, next: Next) -> Response {
        if request.uri().query().is_some() {
            let sentry_request = sentry_request(&request);
            sentry::configure_scope(|scope| {
                if let Some(span) = scope.get_span() {
                    span.set_request(sentry_request);
                }
            });
        }

        let method = request.method().clone();
        let path = request.uri().path().to_owned();

        let response = next.run(request).await;

        if response.status() == StatusCode::INTERNAL_SERVER_ERROR {
            sentry::capture_message(
                &format!("Internal Server Error: {} {}", method, path),
                sentry::Level::Error,
            );
        }

        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, middleware, routing::get};
    use tower::ServiceExt;

    #[test]
    fn strip_query_removes_query_and_fragment_from_url() -> Result<(), Box<dyn std::error::Error>> {
        let mut request = sentry::protocol::Request {
            url: Some("http://h/dashboard/logs/ws?token=secret#x".parse()?),
            query_string: Some("token=secret".to_owned()),
            ..Default::default()
        };

        strip_query(&mut request);

        assert_eq!(request.query_string, None);
        assert_eq!(
            request.url.as_ref().map(|url| url.as_str()),
            Some("http://h/dashboard/logs/ws")
        );
        Ok(())
    }

    #[test]
    fn middleware_scrubs_transaction_and_error_event() -> Result<(), Box<dyn std::error::Error>> {
        async fn internal_error() -> StatusCode {
            StatusCode::INTERNAL_SERVER_ERROR
        }

        let app = Router::new()
            .route("/x", get(internal_error))
            .layer(middleware::from_fn(Sentry::capture_errors_middleware));
        let request = Request::builder()
            .uri("/x?token=secret")
            .header(header::HOST, "h")
            .body(Body::empty())?;
        let transaction_url = "http://h/x?token=secret".parse()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let envelopes = sentry::test::with_captured_envelopes_options(
            || {
                let transaction = sentry::start_transaction(sentry::TransactionContext::new(
                    "GET /x",
                    "http.server",
                ));
                transaction.set_request(sentry::protocol::Request {
                    method: Some("GET".to_owned()),
                    url: Some(transaction_url),
                    ..Default::default()
                });
                sentry::configure_scope(|scope| scope.set_span(Some(transaction.clone().into())));

                let response = runtime.block_on(app.oneshot(request));
                assert!(matches!(
                    response,
                    Ok(response) if response.status() == StatusCode::INTERNAL_SERVER_ERROR
                ));
                transaction.finish();
            },
            sentry::ClientOptions {
                traces_sample_rate: 1.0,
                ..Default::default()
            },
        );

        let events = envelopes
            .iter()
            .filter_map(|envelope| envelope.event())
            .collect::<Vec<_>>();
        assert!(
            events
                .iter()
                .any(|event| { event.message.as_deref() == Some("Internal Server Error: GET /x") })
        );
        let event_json = events
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()?
            .join("");
        assert!(!event_json.contains("secret"));

        let transaction_data = envelopes
            .iter()
            .flat_map(|envelope| envelope.items())
            .filter_map(|item| match item {
                sentry::protocol::EnvelopeItem::Transaction(transaction) => Some(transaction),
                _ => None,
            })
            .map(|transaction| {
                let url = transaction
                    .request
                    .as_ref()
                    .and_then(|request| request.url.as_ref())
                    .map(|url| url.as_str().to_owned());
                serde_json::to_string(transaction).map(|json| (url, json))
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(transaction_data.len(), 1);
        assert_eq!(transaction_data[0].0.as_deref(), Some("http://h/x"));
        assert!(!transaction_data[0].1.contains("secret"));
        Ok(())
    }
}
