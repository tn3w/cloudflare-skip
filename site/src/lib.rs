use axum::{
    Form, Router,
    extract::{ConnectInfo, State},
    http::StatusCode,
    routing::post,
};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};

const SITEVERIFY: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";

#[derive(Deserialize)]
struct Submission {
    #[serde(rename = "cf-turnstile-response")]
    token: String,
}

pub fn router(secret: String) -> Router {
    Router::new()
        .route("/turnstile/verify", post(verify))
        .with_state((Client::new(), secret))
}

async fn verify(
    State((client, secret)): State<(Client, String)>,
    ConnectInfo(visitor): ConnectInfo<SocketAddr>,
    Form(Submission { token }): Form<Submission>,
) -> (StatusCode, &'static str) {
    let form = json!({ "secret": secret, "response": token, "remoteip": visitor.ip() });
    match is_accepted(client, form).await {
        Ok(true) => (StatusCode::OK, "✅ You passed the challenge.\n"),
        Ok(false) => (StatusCode::FORBIDDEN, "❌ Turnstile verification failed.\n"),
        Err(_) => (StatusCode::BAD_GATEWAY, "❌ Cloudflare does not answer.\n"),
    }
}

async fn is_accepted(client: Client, form: Value) -> reqwest::Result<bool> {
    let request = client
        .post(SITEVERIFY)
        .timeout(Duration::from_secs(10))
        .json(&form);
    let outcome: Value = request.send().await?.json().await?;
    Ok(outcome["success"] == true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    const ALWAYS_PASSES: &str = "1x0000000000000000000000000000000AA";
    const ALWAYS_FAILS: &str = "2x0000000000000000000000000000000AA";

    async fn status(secret: &str, request: Request<Body>) -> StatusCode {
        router(secret.into())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }

    fn submission() -> Request<Body> {
        Request::post("/turnstile/verify")
            .header("content-type", "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 0))))
            .body("cf-turnstile-response=XXXX.DUMMY.TOKEN.XXXX".into())
            .unwrap()
    }

    #[tokio::test]
    async fn cloudflare_decides_about_tokens() {
        assert_eq!(status(ALWAYS_PASSES, submission()).await, StatusCode::OK);
        assert_eq!(
            status(ALWAYS_FAILS, submission()).await,
            StatusCode::FORBIDDEN
        );
    }
}
