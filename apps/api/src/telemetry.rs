//! Logging, tracing and error reporting, and what of a request they may show (20 section 8).

use std::borrow::Cow;

use axum::extract::{MatchedPath, Request};
use axum::http::header::HOST;
use axum::middleware::Next;
use axum::response::Response;
use sentry::TransactionOrSpan;
use sentry::integrations::tracing::{BreadcrumbLayer, ErrorLayer, SpanLayer};
use sentry::protocol::{self, Event, Url};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

use crate::config::{Config, LogFormat};

/// Log filter used when `RUST_LOG` is not set.
const DEFAULT_LOG_FILTER: &str = "info,tower_http=info";

/// The rest of a path under this prefix is a push token: `DELETE /v1/me/devices/{push_token}`.
const DEVICE_PATH: &str = "/v1/me/devices/";

/// What logs and Sentry show in place of a push token.
const REDACTED: &str = "[redacted]";

/// The only request headers Sentry receives. They identify the request and the app build; the
/// client's address, its user agent, cookies and credentials are not among them.
const REPORTED_HEADERS: [&str; 5] = [
    "content-length",
    "content-type",
    "x-app-platform",
    "x-app-version-code",
    "x-request-id",
];

/// Starts the Sentry client when `SENTRY_DSN` is set. Keep the returned guard alive for the
/// lifetime of the process so queued events are sent before it exits.
pub fn init_sentry(config: &Config) -> Option<sentry::ClientInitGuard> {
    let dsn = config.sentry_dsn.as_deref()?;
    let options = sentry::ClientOptions::new()
        .dsn(dsn)
        .maybe_release(sentry::release_name!())
        .environment(config.app_env.as_str())
        // Trace a share of requests to stay inside the free quota.
        .traces_sample_rate(0.1)
        .before_send(scrub_event);
    Some(sentry::init(options))
}

/// Installs the global subscriber. Logs go to stdout. Sentry receives request spans,
/// breadcrumbs, and an issue for every `ERROR` event. Without a DSN the Sentry layers do nothing.
pub fn init_tracing(config: &Config) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(SpanLayer::new().with_filter(LevelFilter::INFO))
        .with(BreadcrumbLayer::new().with_filter(LevelFilter::INFO))
        .with(ErrorLayer::new().with_filter(LevelFilter::ERROR));

    match config.log_format {
        LogFormat::Json => registry.with(fmt::layer().json()).init(),
        LogFormat::Pretty => registry.with(fmt::layer()).init(),
    }
}

/// A request path as logs and Sentry show it: the push token of `/v1/me/devices/{push_token}`
/// becomes `[redacted]` (20 section 8.1). Other paths are unchanged.
pub fn redacted_path(path: &str) -> Cow<'_, str> {
    match path.strip_prefix(DEVICE_PATH) {
        Some(token) if !token.is_empty() => Cow::Owned(format!("{DEVICE_PATH}{REDACTED}")),
        _ => Cow::Borrowed(path),
    }
}

/// What Sentry may keep of a request (20 section 8.4): the method, the URL with its path
/// redacted and without its query string, and the [`REPORTED_HEADERS`]. The query string goes
/// because staff searches put email addresses and phone numbers there.
pub fn scrub_request(request: &protocol::Request) -> protocol::Request {
    protocol::Request {
        url: request.url.as_ref().map(|url| {
            let mut url = url.clone();
            let path = redacted_path(url.path()).into_owned();
            url.set_path(&path);
            url.set_query(None);
            url.set_fragment(None);
            url
        }),
        method: request.method.clone(),
        headers: request
            .headers
            .iter()
            .filter(|(name, _)| {
                REPORTED_HEADERS
                    .iter()
                    .any(|reported| name.eq_ignore_ascii_case(reported))
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        ..protocol::Request::default()
    }
}

/// `before_send`: an error event keeps only what [`scrub_request`] keeps of its request.
/// Sentry's own IP scrubbing covers `user.ip_address`, not the request headers.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature `ClientOptions::before_send` takes"
)]
fn scrub_event(mut event: Event<'static>) -> Option<Event<'static>> {
    event.request = event.request.as_ref().map(scrub_request);
    Some(event)
}

/// Gives the request's Sentry transaction what [`scrub_request`] keeps of the request, in place
/// of the full copy that `SentryHttpLayer` attached, and keeps a push token out of the name of a
/// transaction whose path has no route. Sentry has no `before_send` for transactions, so this
/// runs as middleware just inside `SentryHttpLayer`, while the transaction is the scope's span:
/// further in, the request span's Sentry span takes its place.
pub async fn scrub_transaction(request: Request, next: Next) -> Response {
    sentry::configure_scope(|scope| {
        if let Some(transaction @ TransactionOrSpan::Transaction(_)) = scope.get_span() {
            transaction.set_request(scrub_request(&sentry_request(&request)));
            if request.extensions().get::<MatchedPath>().is_none() {
                let path = redacted_path(request.uri().path());
                transaction.set_name(&format!("{} {path}", request.method()));
            }
        }
    });
    next.run(request).await
}

/// The request as `SentryHttpLayer` copies it: the method, the URL and the headers.
fn sentry_request(request: &Request) -> protocol::Request {
    let uri = request.uri();
    let host = match uri.authority() {
        Some(authority) => Some(authority.as_str()),
        None => request
            .headers()
            .get(HOST)
            .and_then(|host| host.to_str().ok()),
    };
    let url = host.and_then(|host| {
        let scheme = uri.scheme_str().unwrap_or("http");
        Url::parse(&format!("{scheme}://{host}{}", uri.path())).ok()
    });
    protocol::Request {
        url,
        method: Some(request.method().to_string()),
        headers: request
            .headers()
            .iter()
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
            .collect(),
        ..protocol::Request::default()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    use axum::http::StatusCode;
    use sentry::protocol::EnvelopeItem;
    use sentry::{Envelope, SentryFutureExt, Transport};
    use sqlx::PgPool;

    use super::*;
    use crate::test_support::TestApp;

    #[test]
    fn only_the_push_token_is_redacted() {
        assert_eq!(
            redacted_path("/v1/me/devices/fcm:token-1"),
            "/v1/me/devices/[redacted]"
        );
        assert_eq!(
            redacted_path("/v1/me/devices/fcm:token-1/more"),
            "/v1/me/devices/[redacted]"
        );
        for path in [
            "/v1/me/devices",
            "/v1/me/devices/",
            "/v1/me",
            "/v1/profiles/x",
        ] {
            assert!(matches!(redacted_path(path), Cow::Borrowed(same) if same == path));
        }
    }

    #[test]
    fn sentry_keeps_the_method_the_path_and_the_listed_headers() {
        let headers = [
            ("content-type", "application/json"),
            ("x-app-version-code", "14"),
            ("x-request-id", "abc"),
            ("user-agent", "KhandaniRishta/1.4"),
            ("cf-connecting-ip", "203.0.113.7"),
            ("authorization", "Bearer secret"),
            ("referer", "https://khandanirishta.app/profiles/KR12345678"),
        ];
        let copied = protocol::Request {
            url: Some(
                "http://api.example.test/v1/admin/users?q=ali%40example.com"
                    .parse()
                    .unwrap(),
            ),
            method: Some("GET".into()),
            data: Some("{}".into()),
            cookies: Some("session=1".into()),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            ..protocol::Request::default()
        };
        let kept = scrub_request(&copied);
        assert_eq!(
            kept.url.as_ref().map(Url::as_str),
            Some("http://api.example.test/v1/admin/users")
        );
        assert_eq!(kept.method.as_deref(), Some("GET"));
        assert_eq!(
            kept.headers.keys().map(String::as_str).collect::<Vec<_>>(),
            ["content-type", "x-app-version-code", "x-request-id"]
        );
        assert_eq!((kept.data, kept.cookies), (None, None));

        let device = protocol::Request {
            url: Some(
                "http://api.example.test/v1/me/devices/fcm:token-1"
                    .parse()
                    .unwrap(),
            ),
            ..protocol::Request::default()
        };
        let event = scrub_event(Event {
            request: Some(device),
            ..Event::default()
        })
        .expect("events are kept");
        assert_eq!(
            event
                .request
                .and_then(|request| request.url)
                .as_ref()
                .map(Url::path),
            Some("/v1/me/devices/[redacted]")
        );
    }

    /// Envelopes on their way to Sentry.
    #[derive(Default)]
    struct Sent(Mutex<Vec<Envelope>>);

    impl Transport for Sent {
        fn send_envelope(&self, envelope: Envelope) {
            self.0.lock().unwrap().push(envelope);
        }
    }

    /// Log output.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl Write for Logs {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A failing `DELETE /v1/me/devices/{push_token}` and a path with a push token but no route,
    /// through the whole stack, with Sentry and logging set up as in production (every request
    /// traced): neither the logs nor anything sent to Sentry carry the push token, the client IP,
    /// the user agent or the bearer token.
    #[sqlx::test]
    async fn a_failed_device_removal_reports_no_personal_data(db: PgPool) {
        const PUSH_TOKEN: &str = "fcm-token-that-stays-private";
        const IP: &str = "203.0.113.77";
        const USER_AGENT: &str = "KhandaniRishta/1.4 (Android 17)";

        let app = TestApp::new(db).await;
        let user = app.member().await;
        // Without its table the removal fails: the handler logs an error, Sentry gets an event.
        sqlx::query("ALTER TABLE user_devices RENAME TO user_devices_gone")
            .execute(app.db())
            .await
            .unwrap();

        let sent = Arc::new(Sent::default());
        let options = sentry::ClientOptions::new()
            .dsn("https://public@sentry.invalid/1")
            .transport(sent.clone())
            .traces_sample_rate(1.0)
            .before_send(scrub_event);
        let client = Arc::new(sentry::Client::from(options));
        let hub = Arc::new(sentry::Hub::new(Some(client), Arc::default()));

        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::registry()
            .with(SpanLayer::new().with_filter(LevelFilter::INFO))
            .with(BreadcrumbLayer::new().with_filter(LevelFilter::INFO))
            .with(ErrorLayer::new().with_filter(LevelFilter::ERROR))
            .with(fmt::layer().json().with_writer(move || writer.clone()));
        let _logging = tracing::subscriber::set_default(subscriber);

        let headers = [
            ("host", "api.example.test"),
            ("cf-connecting-ip", IP),
            ("user-agent", USER_AGENT),
        ];
        let removal = format!("/v1/me/devices/{PUSH_TOKEN}");
        let response = app
            .request_with_headers("DELETE", &removal, Some(&user.token), None, &headers)
            .bind_hub(hub.clone())
            .await;
        assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
        let unrouted = format!("/v1/me/devices/{PUSH_TOKEN}/extra");
        let response = app
            .request_with_headers("GET", &unrouted, Some(&user.token), None, &headers)
            .bind_hub(hub)
            .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND);

        let envelopes = sent.0.lock().unwrap();
        let mut reported = Vec::new();
        for envelope in envelopes.iter() {
            envelope.to_writer(&mut reported).unwrap();
        }
        let reported = String::from_utf8_lossy(&reported);
        let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        for (output, text) in [("the logs", &*logged), ("Sentry", &*reported)] {
            assert!(
                text.contains("/v1/me/devices/[redacted]"),
                "{output}: {text}"
            );
            for private in [PUSH_TOKEN, IP, USER_AGENT, user.token.as_str()] {
                assert!(!text.contains(private), "{output} carry {private}: {text}");
            }
        }

        let items = || envelopes.iter().flat_map(Envelope::items);
        let transactions: Vec<_> = items()
            .filter_map(|item| match item {
                EnvelopeItem::Transaction(transaction) => Some(transaction),
                _ => None,
            })
            .collect();
        assert_eq!(
            transactions
                .iter()
                .map(|transaction| transaction.name.as_deref())
                .collect::<Vec<_>>(),
            [
                Some("DELETE /v1/me/devices/{push_token}"),
                Some("GET /v1/me/devices/[redacted]")
            ]
        );
        let event = items()
            .find_map(|item| match item {
                EnvelopeItem::Event(event) => Some(event),
                _ => None,
            })
            .expect("the error is reported");
        for request in [&transactions[0].request, &event.request] {
            let request = request.as_ref().expect("the request is attached");
            assert_eq!(
                request.url.as_ref().map(Url::as_str),
                Some("http://api.example.test/v1/me/devices/[redacted]")
            );
            let headers = &request.headers;
            assert!(
                headers
                    .keys()
                    .all(|name| REPORTED_HEADERS.contains(&name.as_str())),
                "{headers:?}"
            );
            assert!(headers.contains_key("x-request-id"));
        }
    }
}
