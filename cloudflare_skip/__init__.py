"""Skip Cloudflare challenges: a headless browser solves once, curl_cffi reuses it."""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import urlparse

from curl_cffi import requests
from websockets.sync.client import connect

CACHE_FILE = Path.home() / ".cache" / "cloudflare_skip.json"
TIMEOUT_SECONDS = 30
POLL_SECONDS = 0.02
RETICK_SECONDS = 2
DOM_CHANGES = {
    "DOM.documentUpdated",
    "DOM.childNodeInserted",
    "DOM.shadowRootPushed",
    "DOM.setChildNodes",
}
TURNSTILE_HOST = "challenges.cloudflare.com"
TOKEN_SCRIPT = "document.querySelector('[name=cf-turnstile-response]')?.value"
RENDER_SCRIPT = """(() => {
  if (window.skipToken || window.skipRendering || !document.body) return window.skipToken;
  window.skipRendering = true;
  const options = {...%s, callback: token => window.skipToken = token};
  const render = () => turnstile.render(
    document.body.appendChild(document.createElement("div")), options);
  if (window.turnstile) return render() && null;
  const script = document.createElement("script");
  script.src = "https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit";
  script.onload = render;
  document.head.append(script);
})()"""
BROWSERS = (
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "chrome",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
)
PLATFORMS = {
    "win32": "Windows NT 10.0; Win64; x64",
    "darwin": "Macintosh; Intel Mac OS X 10_15_7",
}

sandbox_blocked = False

__all__ = ["ChallengeError", "get", "solve", "solve_turnstile"]


class ChallengeError(RuntimeError):
    """Cloudflare still challenges the request after a solved clearance."""


class DevTools:
    """Minimal Chrome DevTools Protocol client over one websocket."""

    def __init__(self, connection):
        self.connection = connection
        self.counter = 0
        self.events = []

    def send(self, method: str, session: str | None = None, **params) -> dict:
        """Call a CDP method, optionally in a session, and return its result."""
        self.counter += 1
        message = {"id": self.counter, "method": method, "params": params}
        if session:
            message["sessionId"] = session
        self.connection.send(json.dumps(message))
        while True:
            reply = json.loads(self.connection.recv(timeout=TIMEOUT_SECONDS))
            if reply.get("id") == self.counter:
                return reply.get("result", {})
            self.events.append(reply)

    def attach(self, target: dict) -> str:
        """Attach to a target in flat mode and return its session id."""
        options = {"targetId": target["targetId"], "flatten": True}
        return self.send("Target.attachToTarget", **options)["sessionId"]

    def targets(self, kind: str) -> list[dict]:
        """List the browser's targets of one type, such as page or iframe."""
        targets = self.send("Target.getTargets")["targetInfos"]
        return [target for target in targets if target["type"] == kind]

    def press_space(self, session: str):
        """Press and release Space in the session's focused element."""
        key = {"key": " ", "code": "Space", "windowsVirtualKeyCode": 32}
        self.send("Input.dispatchKeyEvent", session, type="keyDown", text=" ", **key)
        time.sleep(POLL_SECONDS)
        self.send("Input.dispatchKeyEvent", session, type="keyUp", **key)
        time.sleep(POLL_SECONDS)


def find_browser() -> str:
    """Return the path of the first Chrome or Chromium found."""
    for name in (os.environ.get("CHROME_PATH"), *BROWSERS):
        if name and (path := shutil.which(name)):
            return path
    raise FileNotFoundError("Chrome or Chromium not found, set CHROME_PATH")


def headful_user_agent(executable: str) -> str:
    """Build the user agent a windowed Chrome of this version sends."""
    output = subprocess.run([executable, "--version"], capture_output=True, text=True)
    major = re.search(r"(\d+)\.\d+\.\d+", output.stdout)[1]
    platform = PLATFORMS.get(sys.platform, "X11; Linux x86_64")
    return (
        f"Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) "
        f"Chrome/{major}.0.0.0 Safari/537.36"
    )


def free_port() -> int:
    """Pick an unused local TCP port for remote debugging."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def browser_arguments(executable: str, profile: str, user_agent: str, headless: bool):
    """Build the Chrome command line for a fresh, isolated profile."""
    arguments = [
        executable,
        f"--remote-debugging-port={free_port()}",
        f"--user-data-dir={profile}",
        f"--user-agent={user_agent}",
        "--no-first-run",
        "--disable-dev-shm-usage",
    ]
    if sandbox_blocked or (os.name == "posix" and os.geteuid() == 0):
        arguments.append("--no-sandbox")
    if headless:
        arguments.append("--headless=new")
    return arguments


def wait_for_endpoint(process: subprocess.Popen, log: Path) -> str:
    """Wait for Chrome to log its DevTools websocket URL."""
    deadline = time.monotonic() + TIMEOUT_SECONDS
    while process.poll() is None and time.monotonic() < deadline:
        if endpoint := re.search(r"ws://\S+", log.read_text()):
            return endpoint[0]
        time.sleep(0.01)
    fatal = [line for line in log.read_text().splitlines() if "FATAL" in line]
    reason = fatal[0] if fatal else f"exit code {process.returncode}"
    raise RuntimeError(f"browser did not start: {reason}")


def start_browser(arguments: list[str], log: Path) -> tuple[subprocess.Popen, str]:
    """Launch Chrome, falling back to --no-sandbox if the sandbox is blocked."""
    with log.open("w") as output:
        process = subprocess.Popen(
            [*arguments, "about:blank"], stdout=output, stderr=output
        )
    try:
        return process, wait_for_endpoint(process, log)
    except RuntimeError as error:
        process.kill()
        process.wait()
        if "No usable sandbox" not in str(error) or "--no-sandbox" in arguments:
            raise
        global sandbox_blocked
        sandbox_blocked = True
        return start_browser([*arguments, "--no-sandbox"], log)


@contextmanager
def open_browser(
    user_agent: str, executable: str, headless: bool = True, flags: tuple[str, ...] = ()
):
    """Run Chrome in a temporary profile and yield a DevTools client."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as profile:
        arguments = browser_arguments(executable, profile, user_agent, headless)
        log = Path(profile, "chrome.log")
        process, endpoint = start_browser([*arguments, *flags], log)
        try:
            with connect(endpoint, max_size=None) as connection:
                yield DevTools(connection)
        finally:
            process.kill()
            process.wait()


def find_checkbox(node: dict) -> int | None:
    """Find the checkbox node id in a DOM tree, shadow roots included."""
    if node.get("nodeName") == "INPUT" and "checkbox" in node.get("attributes", []):
        return node["nodeId"]
    children = [*node.get("children", []), *node.get("shadowRoots", [])]
    return next(filter(None, map(find_checkbox, children)), None)


def turnstile_changed(event: dict, sessions: dict, turnstiles: set) -> str | None:
    """Track Turnstile frame sessions, return one whose DOM just changed."""
    method, params = event.get("method"), event.get("params", {})
    target = params.get("targetInfo", {})
    if method == "Target.attachedToTarget":
        sessions[target["targetId"]] = params["sessionId"]
    if method == "Target.detachedFromTarget":
        turnstiles.discard(params["sessionId"])
    if TURNSTILE_HOST in target.get("url", "") and target["targetId"] in sessions:
        turnstiles.add(sessions[target["targetId"]])
        return sessions[target["targetId"]]
    if method in DOM_CHANGES and event.get("sessionId") in turnstiles:
        return event["sessionId"]
    return None


def tick_checkbox(browser: DevTools, page: str, turnstile: str) -> bool:
    """Focus the Turnstile checkbox and press Space; True if it was there."""
    document = browser.send("DOM.getDocument", turnstile, depth=-1, pierce=True)
    checkbox = find_checkbox(document.get("root", {}))
    if not checkbox:
        return False
    browser.send("DOM.focus", turnstile, nodeId=checkbox)
    browser.press_space(page)
    return True


def read_cookies(browser: DevTools, page: str, url: str) -> dict | None:
    """Return the page's cookies once cf_clearance is among them."""
    cookies = browser.send("Network.getCookies", page, urls=[url])["cookies"]
    cookies = {cookie["name"]: cookie["value"] for cookie in cookies}
    return cookies if "cf_clearance" in cookies else None


def token_reader(options: dict):
    """Make a reader returning the widget token, rendering one if needed."""
    script = RENDER_SCRIPT % json.dumps(options) if options else TOKEN_SCRIPT

    def read_token(browser: DevTools, page: str, url: str) -> str | None:
        reply = browser.send("Runtime.evaluate", page, expression=script)
        return reply.get("result", {}).get("value")

    return read_token


def wait_for(browser: DevTools, page: str, url: str, read):
    """Poll read until it returns a value, ticking Turnstile when Chrome reports it."""
    options = {"autoAttach": True, "waitForDebuggerOnStart": False, "flatten": True}
    browser.send("Target.setAutoAttach", page, **options)
    sessions, turnstiles = {}, set()
    next_tick = 0
    deadline = time.monotonic() + TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        if value := read(browser, page, url):
            return value
        events, browser.events = browser.events, []
        changed = {turnstile_changed(event, sessions, turnstiles) for event in events}
        for turnstile in changed & turnstiles:
            if time.monotonic() > next_tick and tick_checkbox(browser, page, turnstile):
                next_tick = time.monotonic() + RETICK_SECONDS
        time.sleep(POLL_SECONDS)
    raise TimeoutError(f"challenge not solved in {TIMEOUT_SECONDS}s")


def browse(url: str, headless: bool, read) -> tuple:
    """Open url in Chrome and return what read yields plus the user agent."""
    executable = find_browser()
    user_agent = headful_user_agent(executable)
    with open_browser(user_agent, executable, headless) as browser:
        page = browser.attach(browser.targets("page")[0])
        browser.send("Page.navigate", page, url=url)
        return wait_for(browser, page, url, read), user_agent


def solve(url: str, headless: bool = True) -> dict:
    """Open url in Chrome, tick Turnstile if shown, return cookies and user agent."""
    cookies, user_agent = browse(url, headless, read_cookies)
    return {"cookies": cookies, "user_agent": user_agent}


def solve_turnstile(
    url: str, sitekey: str | None = None, headless: bool = True, **options
) -> str:
    """Return a Turnstile token for url, ticking the checkbox if one is shown.

    Without sitekey the page's own widget is read. With sitekey (for widgets the site
    renders from JavaScript, e.g. after a click) a widget is rendered on the page;
    options such as action or cData go to turnstile.render.
    """
    render_options = {"sitekey": sitekey, **options} if sitekey else {}
    return browse(url, headless, token_reader(render_options))[0]


def is_challenge(response) -> bool:
    """Tell whether Cloudflare answered with a challenge page."""
    return response.headers.get("cf-mitigated") == "challenge"


def load_cache() -> dict:
    """Load cached clearances by host, empty if missing or corrupt."""
    try:
        return json.loads(CACHE_FILE.read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        return {}


def save_clearance(host: str, clearance: dict) -> None:
    """Store a host's clearance atomically, readable by the owner only."""
    CACHE_FILE.parent.mkdir(parents=True, exist_ok=True)
    temporary = CACHE_FILE.with_suffix(".tmp")
    temporary.write_text(json.dumps({**load_cache(), host: clearance}))
    temporary.chmod(0o600)
    temporary.replace(CACHE_FILE)


session = requests.Session(impersonate="chrome")


def fetch(url: str, clearance: dict | None = None, **kwargs) -> requests.Response:
    """GET url with curl_cffi, sending the clearance's cookies and user agent."""
    if clearance:
        headers = {**kwargs.get("headers", {}), "User-Agent": clearance["user_agent"]}
        cookies = {**kwargs.get("cookies", {}), **clearance["cookies"]}
        kwargs = {**kwargs, "headers": headers, "cookies": cookies}
    return session.get(url, **kwargs)


def get(url: str, **kwargs) -> requests.Response:
    """GET url, solving the Cloudflare challenge in a browser only when needed.

    Keyword arguments (params, headers, cookies, timeout, ...) go to curl_cffi. The
    user agent is always the solving browser's, since the clearance is bound to it.
    """
    host = urlparse(url).netloc
    response = fetch(url, load_cache().get(host), **kwargs)
    if not is_challenge(response):
        return response

    clearance = solve(url)
    save_clearance(host, clearance)
    response = fetch(url, clearance, **kwargs)
    if is_challenge(response):
        raise ChallengeError(f"{host} still challenges after a solved clearance")
    return response
