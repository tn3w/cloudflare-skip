mod browser;

use browser::Browser;
use reqwest::header::{COOKIE, HeaderMap, SERVER, USER_AGENT};
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SOLVE_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(20);
const LOOK: Duration = Duration::from_millis(200);
const RETICK: Duration = Duration::from_secs(2);
const SESSION_LIFETIME: i64 = 1800;
const TURNSTILE_HOST: &str = "challenges.cloudflare.com";
const MARKERS: [&str; 2] = ["_cf_chl_opt", "<title>Just a moment"];
const PAGE_HTML: &str = "document.readyState === 'complete' \
    && location.href !== 'about:blank' && document.documentElement.outerHTML";
const TOKEN_SCRIPT: &str =
    "document.querySelector('[name=cf-turnstile-response]')?.value";
const RENDER_SCRIPT: &str = r#"(() => {
  if (window.skipToken || window.skipRendering || !document.body) return window.skipToken;
  window.skipRendering = true;
  const options = {...OPTIONS, callback: token => window.skipToken = token};
  const render = () => turnstile.render(
    document.body.appendChild(document.createElement("div")), options);
  if (window.turnstile) return render() && null;
  const script = document.createElement("script");
  script.src = "https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit";
  script.onload = render;
  document.head.append(script);
})()"#;
const BROWSERS: [&str; 8] = [
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "chrome",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
];
const PLATFORM: &str = if cfg!(target_os = "macos") {
    "Macintosh; Intel Mac OS X 10_15_7"
} else if cfg!(windows) {
    "Windows NT 10.0; Win64; x64"
} else {
    "X11; Linux x86_64"
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("browser {0}")]
    Browser(String),
    #[error("challenge not solved in {}s", SOLVE_TIMEOUT.as_secs())]
    Timeout,
    #[error("no host in {0}")]
    Url(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clearance {
    pub cookies: String,
    pub user_agent: String,
    pub expires: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub status: u16,
    pub body: String,
}

enum Wanted<'a> {
    Clearance,
    Token(&'a str),
}

enum Found {
    Clearance(Clearance, String),
    Token(String),
}

struct Tab {
    browser: Browser,
    session: String,
    user_agent: String,
}

#[derive(Default)]
pub struct Session {
    client: Client,
    clearances: Mutex<HashMap<String, Clearance>>,
    tab: tokio::sync::Mutex<Option<Tab>>,
    solving: tokio::sync::Mutex<()>,
}

pub async fn solve(url: &str) -> Result<Clearance> {
    Session::new().solve(url).await
}

pub async fn solve_turnstile(url: &str, render: Option<&Value>) -> Result<String> {
    Session::new().solve_turnstile(url, render).await
}

pub async fn get(url: &str) -> Result<Page> {
    Session::new().get(url).await
}

pub fn is_challenge(status: u16, headers: &HeaderMap, body: &str) -> bool {
    if headers
        .get("cf-mitigated")
        .is_some_and(|value| value == "challenge")
    {
        return true;
    }
    let cloudflare = headers
        .get(SERVER)
        .is_some_and(|value| value == "cloudflare");
    cloudflare && matches!(status, 403 | 429 | 503) && challenged(body)
}

pub fn with_clearance(request: RequestBuilder, clearance: &Clearance) -> RequestBuilder {
    request
        .header(COOKIE, &clearance.cookies)
        .header(USER_AGENT, &clearance.user_agent)
}

impl Clearance {
    pub fn expired(&self) -> bool {
        self.expires <= now()
    }
}

impl Session {
    pub fn new() -> Session {
        Session::default()
    }

    pub fn with_client(client: Client) -> Session {
        Session {
            client,
            ..Session::default()
        }
    }

    pub fn clearance(&self, host: &str) -> Option<Clearance> {
        let clearances = self.clearances.lock().unwrap();
        clearances
            .get(host)
            .filter(|known| !known.expired())
            .cloned()
    }

    pub fn insert(&self, host: &str, clearance: Clearance) {
        self.clearances
            .lock()
            .unwrap()
            .insert(host.into(), clearance);
    }

    pub async fn get(&self, url: &str) -> Result<Page> {
        let host = host(url)?;
        let known = self.clearance(&host);
        if let Some(page) = self.fetch(url, known.as_ref()).await? {
            return Ok(page);
        }
        let _solving = self.solving.lock().await;
        let fresh = self.clearance(&host);
        if fresh.is_some()
            && fresh != known
            && let Some(page) = self.fetch(url, fresh.as_ref()).await?
        {
            return Ok(page);
        }
        let (clearance, html) = self.solve_page(url).await?;
        if let Some(page) = self.fetch(url, Some(&clearance)).await? {
            return Ok(page);
        }
        Ok(Page {
            status: 200,
            body: html,
        })
    }

    pub async fn solve(&self, url: &str) -> Result<Clearance> {
        Ok(self.solve_page(url).await?.0)
    }

    pub async fn solve_page(&self, url: &str) -> Result<(Clearance, String)> {
        let host = host(url)?;
        let Found::Clearance(clearance, html) =
            self.browse(url, Wanted::Clearance).await?
        else {
            return Err(Error::Timeout);
        };
        self.insert(&host, clearance.clone());
        Ok((clearance, html))
    }

    pub async fn solve_turnstile(
        &self,
        url: &str,
        render: Option<&Value>,
    ) -> Result<String> {
        let script = token_script(render);
        let Found::Token(token) = self.browse(url, Wanted::Token(&script)).await? else {
            return Err(Error::Timeout);
        };
        Ok(token)
    }

    async fn fetch(
        &self,
        url: &str,
        clearance: Option<&Clearance>,
    ) -> Result<Option<Page>> {
        let mut request = self.client.get(url);
        if let Some(clearance) = clearance {
            request = with_clearance(request, clearance);
        }
        let response = request.send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.text().await?;
        Ok((!is_challenge(status, &headers, &body)).then_some(Page { status, body }))
    }

    async fn browse(&self, url: &str, wanted: Wanted<'_>) -> Result<Found> {
        let mut tab = self.tab.lock().await;
        if tab.as_ref().is_none_or(|open| !open.browser.alive()) {
            *tab = Some(Tab::open().await?);
        }
        tab.as_ref().unwrap().wait(url, &wanted).await
    }
}

impl Tab {
    async fn open() -> Result<Tab> {
        let program = find_browser()?;
        let version = browser_version(&program)
            .map_err(|error| Error::Browser(error.to_string()))?;
        let user_agent = browser_agent(&version)
            .ok_or_else(|| Error::Browser(format!("without version: {version}")))?;
        let browser = Browser::launch(&program, &user_agent).await?;
        let session = async {
            let created = json!({"url": "about:blank"});
            let created = browser.call(None, "Target.createTarget", created).await?;
            let attach = json!({"targetId": created["targetId"], "flatten": true});
            let attached = browser.call(None, "Target.attachToTarget", attach).await?;
            Some(attached["sessionId"].as_str()?.to_string())
        };
        let session = session
            .await
            .ok_or(Error::Browser("tab not opened".into()))?;
        Ok(Tab {
            browser,
            session,
            user_agent,
        })
    }

    async fn page(&self, method: &str, params: Value) -> Option<Value> {
        self.browser.call(Some(&self.session), method, params).await
    }

    async fn evaluate(&self, expression: &str) -> Option<Value> {
        let params = json!({"expression": expression, "returnByValue": true});
        let reply = self.page("Runtime.evaluate", params).await?;
        Some(reply["result"]["value"].clone())
    }

    async fn wait(&self, url: &str, wanted: &Wanted<'_>) -> Result<Found> {
        let navigated = self
            .page("Page.navigate", json!({"url": "about:blank"}))
            .await;
        navigated.ok_or(Error::Browser("did not navigate".into()))?;
        let loaded = self.page("Page.navigate", json!({"url": url})).await;
        let loaded = loaded.unwrap_or_default();
        if let Some(error) = loaded["errorText"].as_str() {
            return Err(Error::Browser(format!("did not load {url}: {error}")));
        }
        let started = Instant::now();
        let mut next_look = started;
        while started.elapsed() < SOLVE_TIMEOUT {
            tokio::time::sleep(POLL).await;
            if let Some(found) = self.read(url, wanted).await {
                return Ok(found);
            }
            if Instant::now() >= next_look {
                let ticked = self.tick().await.is_some();
                next_look = Instant::now() + if ticked { RETICK } else { LOOK };
            }
        }
        Err(Error::Timeout)
    }

    async fn read(&self, url: &str, wanted: &Wanted<'_>) -> Option<Found> {
        let Wanted::Token(script) = wanted else {
            let (clearance, html) = self.cleared(url).await?;
            return Some(Found::Clearance(clearance, html));
        };
        let token = self.evaluate(script).await?;
        let token = token.as_str().filter(|token| !token.is_empty())?;
        Some(Found::Token(token.into()))
    }

    async fn cleared(&self, url: &str) -> Option<(Clearance, String)> {
        let cookies = json!({"urls": [url]});
        let cookies = self.page("Network.getCookies", cookies).await?;
        let solved = clearance(&cookies["cookies"], &self.user_agent)?;
        let html = self.evaluate(PAGE_HTML).await?;
        let html = html.as_str().filter(|html| !challenged(html))?;
        Some((solved, html.into()))
    }

    async fn tick(&self) -> Option<()> {
        let targets = self
            .browser
            .call(None, "Target.getTargets", json!({}))
            .await?;
        let frame = targets["targetInfos"].as_array()?.iter().find(|target| {
            let url = target["url"].as_str().unwrap_or_default();
            target["type"] == "iframe" && url.contains(TURNSTILE_HOST)
        })?;
        let attach = json!({"targetId": frame["targetId"], "flatten": true});
        let attached = self
            .browser
            .call(None, "Target.attachToTarget", attach)
            .await?;
        let frame_session = attached["sessionId"].as_str()?;
        let focused = self.focus_checkbox(frame_session).await;
        let detach = json!({"sessionId": frame_session});
        self.browser
            .call(None, "Target.detachFromTarget", detach)
            .await;
        focused?;
        self.press_space().await
    }

    async fn focus_checkbox(&self, frame_session: &str) -> Option<()> {
        let session = Some(frame_session);
        let params = json!({"depth": -1, "pierce": true});
        let document = self
            .browser
            .call(session, "DOM.getDocument", params)
            .await?;
        let checkbox = find_checkbox(&document["root"])?;
        let focus = json!({"nodeId": checkbox});
        self.browser.call(session, "DOM.focus", focus).await?;
        Some(())
    }

    async fn press_space(&self) -> Option<()> {
        let key = json!({"key": " ", "code": "Space", "windowsVirtualKeyCode": 32});
        let mut down = key.clone();
        down["type"] = json!("keyDown");
        down["text"] = json!(" ");
        let mut up = key;
        up["type"] = json!("keyUp");
        self.page("Input.dispatchKeyEvent", down).await?;
        self.page("Input.dispatchKeyEvent", up).await?;
        Some(())
    }
}

fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    elapsed.as_secs() as i64
}

fn host(url: &str) -> Result<String> {
    let parsed = Url::parse(url).ok();
    let host = parsed.as_ref().and_then(Url::host_str);
    host.map(String::from).ok_or_else(|| Error::Url(url.into()))
}

fn challenged(html: &str) -> bool {
    MARKERS.iter().any(|marker| html.contains(marker))
}

fn token_script(render: Option<&Value>) -> String {
    match render {
        Some(options) => RENDER_SCRIPT.replace("OPTIONS", &options.to_string()),
        None => TOKEN_SCRIPT.into(),
    }
}

fn find_browser() -> Result<PathBuf> {
    let configured = std::env::var("CHROME_PATH").ok();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let directories: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let names = configured.iter().map(String::as_str).chain(BROWSERS);
    let candidates = names.flat_map(|name| {
        let inside = directories
            .iter()
            .map(move |directory| directory.join(name));
        std::iter::once(PathBuf::from(name)).chain(inside)
    });
    candidates
        .into_iter()
        .find(|candidate| candidate.is_absolute() && candidate.is_file())
        .ok_or_else(|| {
            Error::Browser("Chrome or Chromium not found, set CHROME_PATH".into())
        })
}

fn browser_version(program: &Path) -> std::io::Result<String> {
    if !cfg!(windows) {
        let output = Command::new(program).arg("--version").output()?;
        return Ok(String::from_utf8_lossy(&output.stdout).into());
    }
    // chrome.exe --version opens a window, but its files are in a folder named after it.
    let folder = std::fs::read_dir(program.parent().unwrap_or(program))?;
    let names = folder.flatten().map(|entry| entry.file_name());
    let names = names.map(|name| name.to_string_lossy().into_owned());
    Ok(names.collect::<Vec<_>>().join(" "))
}

fn browser_agent(version: &str) -> Option<String> {
    let major = version.split_whitespace().find_map(|word| {
        let (major, _) = word.split_once('.')?;
        major.parse::<u32>().ok()
    })?;
    Some(format!(
        "Mozilla/5.0 ({PLATFORM}) AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/{major}.0.0.0 Safari/537.36"
    ))
}

fn clearance(cookies: &Value, user_agent: &str) -> Option<Clearance> {
    let cookies = cookies.as_array()?;
    let pass = cookies
        .iter()
        .find(|cookie| cookie["name"] == "cf_clearance")?;
    let expires = pass["expires"].as_f64().unwrap_or(-1.0) as i64;
    let expires = if expires > 0 {
        expires
    } else {
        now() + SESSION_LIFETIME
    };
    let pairs = cookies.iter().filter_map(|cookie| {
        Some(format!(
            "{}={}",
            cookie["name"].as_str()?,
            cookie["value"].as_str()?
        ))
    });
    Some(Clearance {
        cookies: pairs.collect::<Vec<_>>().join("; "),
        user_agent: user_agent.into(),
        expires,
    })
}

fn find_checkbox(node: &Value) -> Option<i64> {
    let attributes = node["attributes"].as_array();
    let checkbox =
        attributes.is_some_and(|list| list.iter().any(|item| item == "checkbox"));
    if node["nodeName"] == "INPUT" && checkbox {
        return node["nodeId"].as_i64();
    }
    let children = ["children", "shadowRoots", "contentDocument"].map(|key| &node[key]);
    let nested = children.into_iter().flat_map(|child| match child {
        Value::Array(list) => list.iter().collect(),
        Value::Object(_) => vec![child],
        _ => Vec::new(),
    });
    nested.into_iter().find_map(find_checkbox)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_futures_can_be_spawned() {
        let session = std::sync::Arc::new(Session::new());
        let url = String::from("not a url");
        let spawned = tokio::spawn(async move { session.get(&url).await.is_err() });
        assert!(spawned.await.unwrap());
    }
    use reqwest::header::HeaderValue;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn detects_challenges() {
        let page = "<html><title>Just a moment...</title></html>";
        let cloudflare = headers(&[("server", "cloudflare")]);
        assert!(is_challenge(
            403,
            &headers(&[("cf-mitigated", "challenge")]),
            ""
        ));
        assert!(is_challenge(503, &cloudflare, page));
        assert!(!is_challenge(200, &cloudflare, page));
        assert!(!is_challenge(403, &headers(&[("server", "nginx")]), page));
        assert!(!is_challenge(
            403,
            &cloudflare,
            "<title>The Glass Orchard</title>"
        ));
    }

    #[test]
    fn builds_agent_without_headless_marker() {
        let agent = browser_agent("Chromium 140.0.7339.80 Arch Linux").unwrap();
        assert!(agent.contains("Chrome/140.0.0.0 Safari"));
        assert!(!agent.contains("Headless"));
        assert_eq!(browser_agent("no version"), None);
    }

    #[test]
    fn reads_clearance_cookies() {
        let cookies = json!([
            {"name": "session", "value": "abc", "expires": -1},
            {"name": "cf_clearance", "value": "pass", "expires": 4102444800.5}
        ]);
        let solved = clearance(&cookies, "agent").unwrap();
        assert_eq!(solved.cookies, "session=abc; cf_clearance=pass");
        assert_eq!(solved.expires, 4102444800);
        assert!(!solved.expired());
        let session_only = json!([{"name": "cf_clearance", "value": "pass"}]);
        assert!(clearance(&session_only, "agent").unwrap().expires > now());
        assert_eq!(
            clearance(&json!([{"name": "session", "value": "abc"}]), "a"),
            None
        );
    }

    #[test]
    fn finds_checkbox_inside_shadow_root() {
        let document = json!({"nodeName": "#document", "children": [
            {"nodeName": "DIV", "shadowRoots": [{"nodeName": "#document-fragment",
              "children": [{"nodeName": "INPUT", "nodeId": 7,
                            "attributes": ["type", "checkbox"]}]}]}
        ]});
        assert_eq!(find_checkbox(&document), Some(7));
        assert_eq!(find_checkbox(&json!({"nodeName": "BODY"})), None);
    }

    #[test]
    fn caches_only_valid_clearances() {
        let session = Session::new();
        let valid = Clearance {
            cookies: "cf_clearance=pass".into(),
            user_agent: "agent".into(),
            expires: now() + 60,
        };
        let expired = Clearance {
            expires: now() - 1,
            ..valid.clone()
        };
        session.insert("books.example.org", valid.clone());
        session.insert("old.example.org", expired);
        assert_eq!(session.clearance("books.example.org"), Some(valid));
        assert_eq!(session.clearance("old.example.org"), None);
        assert_eq!(session.clearance("other.example.org"), None);
    }

    #[test]
    fn reads_hosts_and_token_scripts() {
        assert_eq!(
            host("https://books.example.org:8443/a?b").unwrap(),
            "books.example.org"
        );
        assert!(matches!(host("not a url"), Err(Error::Url(_))));
        assert_eq!(token_script(None), TOKEN_SCRIPT);
        let script = token_script(Some(&json!({"sitekey": "0x4AAA", "action": "play"})));
        assert!(script.contains(r#"{...{"action":"play","sitekey":"0x4AAA"}, callback"#));
    }

    #[test]
    fn sends_clearance_with_request() {
        let known = Clearance {
            cookies: "cf_clearance=pass".into(),
            user_agent: "agent".into(),
            expires: 0,
        };
        let request = with_clearance(Client::new().get("https://example.org"), &known);
        let request = request.build().unwrap();
        assert_eq!(request.headers()[COOKIE], "cf_clearance=pass");
        assert_eq!(request.headers()[USER_AGENT], "agent");
    }
}
