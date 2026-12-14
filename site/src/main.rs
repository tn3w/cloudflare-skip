use axum::middleware::map_request;
use cloudflare_skip_site::{router, trust_local_proxy};
use std::{env, net::SocketAddr};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let secret = env::var("TURNSTILE_SECRET").expect("TURNSTILE_SECRET is set");
    let address = env::args().nth(1).unwrap_or("127.0.0.1:8000".into());
    let listener = TcpListener::bind(&address).await.expect("address is free");
    println!("http://{address}");

    let static_files = memory_serve::load!()
        .enable_clean_url(true)
        .fallback(Some("/404.html"))
        .into_router();
    let router = router(secret)
        .layer(map_request(trust_local_proxy))
        .merge(static_files);

    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service)
        .with_graceful_shutdown(stopped())
        .await
        .expect("server runs");
}

async fn stopped() {
    let mut signals = signal(SignalKind::terminate()).expect("signals work");
    signals.recv().await;
}
