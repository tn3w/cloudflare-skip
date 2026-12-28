use cloudflare_skip::{Error, Session};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const CHALLENGE: &str = "<script>document.cookie = 'cf_clearance=' + Date.now();\
    location.reload()</script>";

fn serve(challenges: Arc<AtomicUsize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let challenges = challenges.clone();
            std::thread::spawn(move || answer(stream.unwrap(), &challenges));
        }
    });
    url
}

fn answer(mut stream: std::net::TcpStream, challenges: &AtomicUsize) {
    let mut buffer = [0; 8192];
    let read = stream.read(&mut buffer).unwrap_or_default();
    let request = String::from_utf8_lossy(&buffer[..read]);
    let (header, body) = if request.contains("cf_clearance=") {
        ("", "passed")
    } else {
        if request.contains("Mozilla") {
            challenges.fetch_add(1, Ordering::Relaxed);
        }
        ("cf-mitigated: challenge\r\n", CHALLENGE)
    };
    let length = body.len();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{header}\
         Connection: close\r\nContent-Length: {length}\r\n\r\n{body}"
    )
    .ok();
}

#[tokio::test]
async fn concurrent_gets_share_one_solve() {
    let challenges = Arc::new(AtomicUsize::new(0));
    let url = serve(challenges.clone());
    let session = Session::new();
    let (first, second, third) =
        tokio::join!(session.get(&url), session.get(&url), session.get(&url));
    for page in [first, second, third] {
        assert!(page.unwrap().body.contains("passed"));
    }
    assert_eq!(challenges.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn unreachable_url_fails_at_once() {
    let started = Instant::now();
    let error = Session::new().solve("http://127.0.0.1:1/").await;
    assert!(matches!(error, Err(Error::Browser(reason)) if reason.contains("ERR_")));
    assert!(started.elapsed() < Duration::from_secs(20));
}
