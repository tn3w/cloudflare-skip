# cloudflare-skip

Skip Cloudflare challenges: solve once in headless Chrome, then reuse the clearance with
fast `reqwest` requests. Rust port of the
[Python package](https://github.com/tn3w/cloudflare-skip). Needs Chrome or Chromium
(on `PATH`, or set `CHROME_PATH`) and a Unix system.

```bash
cargo add cloudflare-skip
cargo install cloudflare-skip   # CLI: cloudflare-skip [--turnstile] <url>
```

```rust
use cloudflare_skip::{Session, is_challenge, solve, solve_turnstile, with_clearance};

let session = Session::new();
let page = session.get("https://cl-skip.tn3w.dev").await?;
println!("{} {}", page.status, page.body);

let clearance = solve("https://cl-skip.tn3w.dev").await?;
let token = solve_turnstile("https://cl-skip.tn3w.dev/turnstile", None).await?;
```

- `Session::get` requests with the cached clearance, solves in the browser when
  `is_challenge(status, headers, body)` says so, and falls back to the page rendered in
  the browser if Cloudflare still challenges the replay.
- `Clearance { cookies, user_agent, expires }` is serde-ready: persist it yourself and
  load it back with `Session::insert(host, clearance)`; read it with
  `Session::clearance(host)`.
- `with_clearance(request, &clearance)` adds the cookies and the browser's user agent to
  any `reqwest` request; the clearance is bound to both and to the solving IP.
- `solve_turnstile(url, Some(&json!({"sitekey": "0x4AAAA...", "action": "play"})))`
  renders a widget with that sitekey instead of reading the page's own.

## Pitfalls from the port

What kept the first Rust versions from solving challenges that the Python library solved:

- **Extra Chromium flags.** `--headless` (old mode), `--no-zygote`, `--in-process-gpu`,
  `--disable-gpu` and turning images off made Cloudflare refuse the browser. Launch with
  only the flags in `browser.rs`.
- **`navigator.webdriver`.** Over `--remote-debugging-pipe` it is `true`; Cloudflare then
  hands out a `cf_clearance` that no HTTP client can use.
  `--disable-blink-features=AutomationControlled` fixes it.
- **Scripts during the challenge.** Running JavaScript in the page while the challenge
  is up keeps it from solving: watch the targets and cookies, read the page afterwards.
- **Late cookie.** `cf_clearance` can arrive about a second after the page looks solved.
- **Not `Send`.** Async closures inside `Session` made its futures impossible to
  `tokio::spawn` (fixed in 1.0.1, with a test that only compiles when they are `Send`).
- **Service sandboxes.** Chromium crashes when the process has `no_new_privs`, when `HOME`
  is not writable, and on Alpine its seccomp filter kills renderers (`pwritev2`): there,
  `CHROMIUM_USER_FLAGS=--disable-seccomp-filter-sandbox`.
