use axum::{
    Form, Router,
    extract::{ConnectInfo, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware::map_response,
    response::{Html, IntoResponse, Response},
    routing::{MethodRouter, get, post},
};
use reqwest::Client;
use serde::Deserialize;
use std::{net::SocketAddr, time::Duration};

const SITEVERIFY: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
const MAX_TOKEN_LENGTH: usize = 2048;
const CACHE: &str = "public, max-age=600, s-maxage=3600, stale-while-revalidate=86400";
const HEADERS: [(&str, &str); 3] = [
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("content-security-policy", "frame-ancestors 'none'"),
];

#[derive(Clone)]
struct Verifier {
    client: Client,
    secret: String,
}

#[derive(Deserialize)]
struct Submission {
    #[serde(rename = "cf-turnstile-response", default)]
    token: String,
}

#[derive(Deserialize)]
struct Outcome {
    success: bool,
}

pub fn router(secret: String) -> Router {
    let client = Client::builder().timeout(Duration::from_secs(10)).build();
    let client = client.expect("TLS is available");

    Router::new()
        .route("/", page(include_str!("../static/index.html")))
        .route(
            "/interactive",
            page(include_str!("../static/interactive.html")),
        )
        .route("/turnstile", page(include_str!("../static/turnstile.html")))
        .route("/turnstile/verify", post(verify))
        .layer(map_response(add_headers))
        .with_state(Verifier { client, secret })
}

fn page(content: &'static str) -> MethodRouter<Verifier> {
    get(move || async move { ([(header::CACHE_CONTROL, CACHE)], Html(content)) })
}

async fn verify(
    State(verifier): State<Verifier>,
    ConnectInfo(visitor): ConnectInfo<SocketAddr>,
    Form(Submission { token }): Form<Submission>,
) -> impl IntoResponse {
    let has_token = !token.is_empty() && token.len() <= MAX_TOKEN_LENGTH;
    if has_token && verifier.accepts(&token, visitor).await {
        return (
            StatusCode::OK,
            Html(include_str!("../templates/passed.html")),
        );
    }
    (
        StatusCode::FORBIDDEN,
        Html(include_str!("../templates/failed.html")),
    )
}

impl Verifier {
    async fn accepts(&self, token: &str, visitor: SocketAddr) -> bool {
        let address = visitor.ip().to_string();
        let form = [
            ("secret", &*self.secret),
            ("response", token),
            ("remoteip", &address),
        ];
        let Ok(response) = self.client.post(SITEVERIFY).form(&form).send().await else {
            return false;
        };
        response
            .json()
            .await
            .is_ok_and(|outcome: Outcome| outcome.success)
    }
}

async fn add_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in HEADERS {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    const ALWAYS_PASSES: &str = "1x0000000000000000000000000000000AA";
    const ALWAYS_FAILS: &str = "2x0000000000000000000000000000000AA";

    async fn status(secret: &str, request: Request<Body>) -> StatusCode {
        let response = router(secret.into()).oneshot(request).await.unwrap();
        response.status()
    }

    fn submission(form: &'static str) -> Request<Body> {
        Request::post("/turnstile/verify")
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 0))))
            .body(Body::from(form))
            .unwrap()
    }

    #[tokio::test]
    async fn pages_exist() {
        for path in ["/", "/interactive", "/turnstile"] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            assert_eq!(status(ALWAYS_PASSES, request).await, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn cloudflare_decides_about_tokens() {
        let token = "cf-turnstile-response=XXXX.DUMMY.TOKEN.XXXX";
        assert_eq!(
            status(ALWAYS_PASSES, submission(token)).await,
            StatusCode::OK
        );
        assert_eq!(
            status(ALWAYS_FAILS, submission(token)).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(ALWAYS_PASSES, submission("")).await,
            StatusCode::FORBIDDEN
        );
    }
}
