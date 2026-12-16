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
