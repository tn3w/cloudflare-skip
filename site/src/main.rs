use std::{env, net::SocketAddr};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    let secret = env::var("TURNSTILE_SECRET").expect("TURNSTILE_SECRET is set");
    let address = env::args().nth(1).unwrap_or("127.0.0.1:8000".into());
    let listener = TcpListener::bind(&address).await.expect("address is free");
    println!("http://{address}");

    let static_files = memory_serve::load!()
        .enable_clean_url(true)
        .fallback(Some("/404.html"))
        .into_router();
    let router = cloudflare_skip_site::router(secret).merge(static_files);

    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service).await.expect("server runs");
}
