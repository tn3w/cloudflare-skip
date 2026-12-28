"""Skip Cloudflare challenges: a headless browser solves once, curl_cffi reuses it."""

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from collections import defaultdict
from contextlib import contextmanager, suppress
from pathlib import Path
from urllib.parse import urlparse

from curl_cffi import requests
from websockets.sync.client import connect

CACHE_FILE = Path.home() / ".cache" / "cloudflare_skip.json"
TIMEOUT_SECONDS = 30
POLL_SECONDS = 0.02
LOOK_SECONDS = 0.2
RETICK_SECONDS = 2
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
    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    os.path.expandvars(r"%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe"),
)
PLATFORMS = {
    "win32": "Windows NT 10.0; Win64; x64",
    "darwin": "Macintosh; Intel Mac OS X 10_15_7",
}

sandbox_blocked = False
solving = defaultdict(threading.Lock)
cache_lock = threading.RLock()

__all__ = ["ChallengeError", "get", "solve", "solve_turnstile"]


class ChallengeError(RuntimeError):
    """Cloudflare still challenges the request after a solved clearance."""


class DevTools:
    def __init__(self, connection):
        self.connection = connection
        self.counter = 0
        self.sessions = {}

    def send(self, method: str, session: str | None = None, **params) -> dict:
        self.counter += 1
        message = {"id": self.counter, "method": method, "params": params}
        if session:
            message["sessionId"] = session
        self.connection.send(json.dumps(message))
        while True:
            reply = json.loads(self.connection.recv(timeout=TIMEOUT_SECONDS))
            if reply.get("id") == self.counter:
                return reply.get("result", {})

    def attach(self, target: dict) -> str | None:
        target_id = target["targetId"]
        if target_id not in self.sessions:
            options = {"targetId": target_id, "flatten": True}
            # A frame can be gone by now, then there is no session.
            reply = self.send("Target.attachToTarget", **options)
            self.sessions[target_id] = reply.get("sessionId")
        return self.sessions[target_id]

    def targets(self, kind: str) -> list[dict]:
        targets = self.send("Target.getTargets")["targetInfos"]
        return [target for target in targets if target["type"] == kind]

    def press_space(self, session: str):
        key = {"key": " ", "code": "Space", "windowsVirtualKeyCode": 32}
        self.send("Input.dispatchKeyEvent", session, type="keyDown", text=" ", **key)
        time.sleep(POLL_SECONDS)
        self.send("Input.dispatchKeyEvent", session, type="keyUp", **key)
        time.sleep(POLL_SECONDS)


def find_browser() -> str:
    for name in (os.environ.get("CHROME_PATH"), *BROWSERS):
        if name and (path := shutil.which(name)):
            return path
    raise FileNotFoundError("Chrome or Chromium not found, set CHROME_PATH")


def browser_version(executable: str) -> str:
    if sys.platform != "win32":
        command = [executable, "--version"]
        return subprocess.run(command, capture_output=True, text=True).stdout
    # chrome.exe --version opens a window, but its files are in a folder named after it.
    return " ".join(path.name for path in Path(executable).parent.glob("*.*.*.*"))


def headful_user_agent(executable: str) -> str:
    version = re.search(r"(\d+)\.\d+\.\d+", browser_version(executable))
    if not version:
        raise RuntimeError(f"{executable} does not tell its version")
    major = version[1]
    platform = PLATFORMS.get(sys.platform, "X11; Linux x86_64")
    return (
        f"Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) "
        f"Chrome/{major}.0.0.0 Safari/537.36"
    )


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def browser_arguments(executable: str, profile: str, user_agent: str, headless: bool):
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
    deadline = time.monotonic() + TIMEOUT_SECONDS
    while process.poll() is None and time.monotonic() < deadline:
        if endpoint := re.search(r"(ws://\S+)\s", log.read_text(errors="replace")):
            return endpoint[1]
        time.sleep(0.01)
    fatal = re.search(".*FATAL.*", log.read_text(errors="replace"))
    reason = fatal[0] if fatal else f"exit code {process.returncode}"
    raise RuntimeError(f"browser did not start: {reason}")


def stop_browser(process: subprocess.Popen) -> None:
    # Chrome's surviving child processes would write into the profile being deleted.
    if os.name == "posix":
        with suppress(ProcessLookupError, PermissionError):
            os.killpg(process.pid, signal.SIGKILL)
    else:
        command = ["taskkill", "/F", "/T", "/PID", str(process.pid)]
        subprocess.run(command, capture_output=True)
    process.wait()


def start_browser(arguments: list[str], log: Path) -> tuple[subprocess.Popen, str]:
    with log.open("w") as output:
        process = subprocess.Popen(
            [*arguments, "about:blank"],
            stdout=output,
            stderr=output,
            start_new_session=True,
            # Chrome leaves its singleton folder behind when it is killed.
            env={**os.environ, "TMPDIR": str(log.parent)},
        )
    try:
        return process, wait_for_endpoint(process, log)
    except BaseException as error:
        stop_browser(process)
        if "No usable sandbox" not in str(error) or "--no-sandbox" in arguments:
            raise
        global sandbox_blocked
        sandbox_blocked = True
        return start_browser([*arguments, "--no-sandbox"], log)


@contextmanager
def open_browser(
    user_agent: str, executable: str, headless: bool = True, flags: tuple[str, ...] = ()
):
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as profile:
        arguments = browser_arguments(executable, profile, user_agent, headless)
        log = Path(profile, "chrome.log")
        process, endpoint = start_browser([*arguments, *flags], log)
        try:
            with connect(endpoint, max_size=None, proxy=None) as connection:
                yield DevTools(connection)
        finally:
            stop_browser(process)


def find_checkbox(node: dict) -> int | None:
    if node.get("nodeName") == "INPUT" and "checkbox" in node.get("attributes", []):
        return node["nodeId"]
    children = [*node.get("children", []), *node.get("shadowRoots", [])]
    return next(filter(None, map(find_checkbox, children)), None)


def tick_checkbox(browser: DevTools, page: str) -> bool:
    for target in browser.targets("iframe"):
        if TURNSTILE_HOST not in target["url"]:
            continue
        frame = browser.attach(target)
        document = browser.send("DOM.getDocument", frame, depth=-1, pierce=True)
        if checkbox := find_checkbox(document.get("root", {})):
            browser.send("DOM.focus", frame, nodeId=checkbox)
            browser.press_space(page)
            return True
    return False


def read_cookies(browser: DevTools, page: str, url: str) -> dict | None:
    cookies = browser.send("Network.getCookies", page, urls=[url])["cookies"]
    cookies = {cookie["name"]: cookie["value"] for cookie in cookies}
    return cookies if "cf_clearance" in cookies else None


def token_reader(options: dict):
    script = RENDER_SCRIPT % json.dumps(options) if options else TOKEN_SCRIPT

    def read_token(browser: DevTools, page: str, url: str) -> str | None:
        reply = browser.send("Runtime.evaluate", page, expression=script)
        return reply.get("result", {}).get("value")

    return read_token


def wait_for(browser: DevTools, page: str, url: str, read):
    next_look = 0
    deadline = time.monotonic() + TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        if value := read(browser, page, url):
            return value
        if time.monotonic() > next_look:
            pause = RETICK_SECONDS if tick_checkbox(browser, page) else LOOK_SECONDS
            next_look = time.monotonic() + pause
        time.sleep(POLL_SECONDS)
    raise TimeoutError(f"challenge not solved in {TIMEOUT_SECONDS}s")


def browse(url: str, headless: bool, read) -> tuple:
    executable = find_browser()
    user_agent = headful_user_agent(executable)
    with open_browser(user_agent, executable, headless) as browser:
        page = browser.attach(browser.targets("page")[0])
        if error := browser.send("Page.navigate", page, url=url).get("errorText"):
            raise ConnectionError(f"{url} did not load: {error}")
        return wait_for(browser, page, url, read), user_agent


def solve(url: str, headless: bool = True) -> dict:
    """Solve the Cloudflare challenge on url in Chrome.

    Args:
        url: Page behind the challenge.
        headless: False shows the browser window (needs a display).

    Returns:
        {"cookies": {...}, "user_agent": "..."}, the cookies including cf_clearance.
        Replay both together, the clearance is bound to that user agent.

    Raises:
        ConnectionError: The browser could not load url.
        TimeoutError: The challenge was not solved within 30s.
    """
    cookies, user_agent = browse(url, headless, read_cookies)
    return {"cookies": cookies, "user_agent": user_agent}


def solve_turnstile(
    url: str, sitekey: str | None = None, headless: bool = True, **options
) -> str:
    """Get a Turnstile token from a page, ticking the checkbox if one is shown.

    Args:
        url: Page that embeds the widget, or where it may be rendered.
        sitekey: Render a widget with this sitekey instead of reading the page's own,
            for widgets the site only renders from JavaScript (e.g. after a click).
        headless: False shows the browser window (needs a display).
        **options: Passed to turnstile.render with sitekey, such as action or cData.

    Returns:
        The cf-turnstile-response token: single-use and valid for 300s.

    Raises:
        ConnectionError: The browser could not load url.
        TimeoutError: No token within 30s.
    """
    render_options = {"sitekey": sitekey, **options} if sitekey else {}
    return browse(url, headless, token_reader(render_options))[0]


def is_challenge(response) -> bool:
    return response.headers.get("cf-mitigated") == "challenge"


def load_cache() -> dict:
    with cache_lock, suppress(FileNotFoundError, ValueError):
        return json.loads(CACHE_FILE.read_text())
    return {}


def save_clearance(host: str, clearance: dict) -> None:
    CACHE_FILE.parent.mkdir(parents=True, exist_ok=True)
    # mkstemp gives every writer its own file, readable by the owner only.
    descriptor, temporary = tempfile.mkstemp(dir=CACHE_FILE.parent)
    with cache_lock:
        with open(descriptor, "w") as output:
            json.dump({**load_cache(), host: clearance}, output)
        os.replace(temporary, CACHE_FILE)


session = requests.Session(impersonate="chrome")


def fetch(url: str, clearance: dict | None = None, **kwargs) -> requests.Response:
    if clearance:
        headers = requests.Headers(kwargs.get("headers"))
        headers["User-Agent"] = clearance["user_agent"]
        cookies = {**dict(kwargs.get("cookies") or {}), **clearance["cookies"]}
        kwargs = {**kwargs, "headers": headers, "cookies": cookies}
    return session.get(url, **kwargs)


def get(url: str, **kwargs) -> requests.Response:
    """GET url, solving the Cloudflare challenge in a browser only when needed.

    Clearances are cached per host in ~/.cache/cloudflare_skip.json and reused.

    Args:
        url: URL to fetch.
        **kwargs: Passed to curl_cffi, such as params, headers, cookies or timeout.
            The User-Agent header is always the solving browser's.

    Returns:
        The curl_cffi response.

    Raises:
        ChallengeError: Cloudflare still challenges after a solved clearance.
        ConnectionError: The browser could not load url.
        TimeoutError: The browser did not solve the challenge within 30s.
    """
    host = urlparse(url).netloc
    known = load_cache().get(host)
    response = fetch(url, known, **kwargs)
    if not is_challenge(response):
        return response

    with solving[host]:
        clearance = load_cache().get(host)
        if clearance == known:
            clearance = solve(url)
            save_clearance(host, clearance)
    response = fetch(url, clearance, **kwargs)
    if is_challenge(response):
        raise ChallengeError(f"{host} still challenges after a solved clearance")
    return response
