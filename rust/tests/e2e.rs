use cloudflare_skip::{Error, Session};

const SITE: &str = "https://cl-skip.tn3w.dev";

async fn with_retry<T>(path: &str, solver: impl AsyncFn(&str) -> Result<T, Error>) -> T {
    let url = format!("{SITE}{path}");
    match solver(&url).await {
        Err(Error::Timeout) => {
            println!("{path} timed out - trying once more");
            solver(&url).await.unwrap()
        }
        result => result.unwrap(),
    }
}

#[tokio::test]
#[ignore = "needs Chrome and the live test site"]
async fn solves_the_test_site() {
    let session = Session::new();
    for path in ["/", "/interactive"] {
        let clearance = with_retry(path, async |url| session.solve(url).await).await;
        assert!(clearance.cookies.contains("cf_clearance="), "{path}");
        let page = session.get(&format!("{SITE}{path}")).await.unwrap();
        assert_eq!(page.status, 200, "{path}");
    }
    let token = with_retry("/turnstile", async |url| {
        session.solve_turnstile(url, None).await
    })
    .await;
    assert!(!token.is_empty());
}
