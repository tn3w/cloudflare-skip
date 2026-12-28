import os
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace

import pytest

import cloudflare_skip

CLEARANCE = {"cookies": {"cf_clearance": "token"}, "user_agent": "agent"}

posix_only = pytest.mark.skipif(os.name != "posix", reason="needs POSIX")
CHALLENGE = "<script>document.cookie = 'cf_clearance=solved'</script>"
WIDGET = """<input name="cf-turnstile-response"><script>
onmessage = event => document.querySelector("input").value = event.data;
document.body.append(Object.assign(document.createElement("iframe"),
  {src: `http://localhost:${location.port}/frame`}));
</script>"""
FRAME = """<body><script>
setTimeout(() => {
  const root = document.body.attachShadow({mode: "closed"});
  root.innerHTML = '<input type="checkbox">';
  root.firstChild.onchange = event =>
    event.isTrusted && parent.postMessage("token", "*");
}, 700);
</script>"""
PAGES = {"/": CHALLENGE, "/widget": WIDGET, "/frame": FRAME}


class FakeCloudflare(BaseHTTPRequestHandler):
    def do_GET(self):
        passed = "cf_clearance=solved" in self.headers.get("Cookie", "")
        body = b"passed" if passed else PAGES.get(self.path, "").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        if self.path == "/" and not passed:
            self.send_header("cf-mitigated", "challenge")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *arguments):
        pass


@pytest.fixture
def site():
    with ThreadingHTTPServer(("127.0.0.1", 0), FakeCloudflare) as server:
        threading.Thread(target=server.serve_forever).start()
        yield f"http://127.0.0.1:{server.server_port}"
        server.shutdown()


def make_response(status_code: int, mitigated: str | None = None):
    headers = {"cf-mitigated": mitigated} if mitigated else {}
    return SimpleNamespace(status_code=status_code, headers=headers)


def fetch_challenged(*args, **kwargs):
    return make_response(403, "challenge")


def fetch_passed(*args, **kwargs):
    return make_response(200)


@pytest.fixture(autouse=True)
def cache_file(tmp_path, monkeypatch):
    path = tmp_path / "cache.json"
    monkeypatch.setattr(cloudflare_skip, "CACHE_FILE", path)
    return path


def test_is_challenge_reads_the_mitigation_header():
    assert cloudflare_skip.is_challenge(make_response(403, "challenge"))
    assert not cloudflare_skip.is_challenge(make_response(200))


def test_checkbox_is_found_inside_shadow_roots():
    checkbox = {"nodeId": 7, "nodeName": "INPUT", "attributes": ["type", "checkbox"]}
    shadow_root = {"nodeId": 3, "children": [checkbox]}
    shadow_host = {"nodeId": 2, "nodeName": "DIV", "shadowRoots": [shadow_root]}
    document = {"nodeId": 1, "nodeName": "#document", "children": [shadow_host]}

    assert cloudflare_skip.find_checkbox(document) == 7
    assert cloudflare_skip.find_checkbox({"nodeId": 3, "nodeName": "DIV"}) is None


def test_clearance_is_cached_per_host():
    cloudflare_skip.save_clearance("a.example", CLEARANCE)
    cloudflare_skip.save_clearance("b.example", CLEARANCE)

    cache = cloudflare_skip.load_cache()
    assert cache == {"a.example": CLEARANCE, "b.example": CLEARANCE}


def test_corrupt_cache_is_ignored(cache_file):
    cache_file.write_text("{broken")

    assert cloudflare_skip.load_cache() == {}


@posix_only
def test_cache_is_readable_by_the_owner_only(cache_file):
    cloudflare_skip.save_clearance("a.example", CLEARANCE)

    assert cache_file.stat().st_mode & 0o777 == 0o600


def test_fetch_forces_the_clearance_user_agent_and_keeps_other_options(monkeypatch):
    sent = {}
    monkeypatch.setattr(
        cloudflare_skip.session, "get", lambda url, **kwargs: sent.update(kwargs)
    )

    cloudflare_skip.fetch(
        "https://a.example/",
        CLEARANCE,
        headers={"user-agent": "mine", "Accept": "text/html"},
        cookies={"session": "1"},
        params={"q": "x"},
    )

    assert dict(sent["headers"]) == {"user-agent": "agent", "accept": "text/html"}
    assert sent["cookies"] == {"session": "1", "cf_clearance": "token"}
    assert sent["params"] == {"q": "x"}


def test_fetch_accepts_missing_and_listed_headers(site):
    for headers in (None, [("Accept", "text/html")]):
        response = cloudflare_skip.fetch(site, CLEARANCE, headers=headers, cookies=None)
        assert response.status_code == 200


def test_clearances_can_be_saved_concurrently(cache_file):
    with ThreadPoolExecutor(8) as pool:
        hosts = [f"{number}.example" for number in range(200)]
        list(pool.map(cloudflare_skip.save_clearance, hosts, [CLEARANCE] * 200))

    assert set(cloudflare_skip.load_cache()) == set(hosts)
    assert list(cache_file.parent.iterdir()) == [cache_file]


def test_concurrent_gets_share_one_browser_solve(site):
    solves = []
    real_solve = cloudflare_skip.solve

    def solve(url):
        solves.append(url)
        return real_solve(url)

    with pytest.MonkeyPatch.context() as patch, ThreadPoolExecutor(5) as pool:
        patch.setattr(cloudflare_skip, "solve", solve)
        responses = list(pool.map(cloudflare_skip.get, [f"{site}/"] * 5))

    assert [response.text for response in responses] == ["passed"] * 5
    assert len(solves) == 1


def test_late_checkbox_in_a_closed_shadow_root_is_ticked(site, monkeypatch):
    monkeypatch.setattr(cloudflare_skip, "TURNSTILE_HOST", "localhost")

    assert cloudflare_skip.solve_turnstile(f"{site}/widget") == "token"


def test_solve_ignores_proxies_for_devtools_and_leaves_no_files(site, monkeypatch):
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
        monkeypatch.setenv(name, "http://127.0.0.1:9")

    # Not tmp_path, it is too long for the socket Chrome creates in there.
    with tempfile.TemporaryDirectory() as folder:
        monkeypatch.setattr(tempfile, "tempdir", folder)
        monkeypatch.setenv("TMPDIR", folder)
        assert cloudflare_skip.solve(site)["cookies"] == {"cf_clearance": "solved"}
        assert os.listdir(folder) == []


def test_unreachable_url_fails_at_once():
    with pytest.raises(ConnectionError, match="ERR_"):
        cloudflare_skip.solve("http://127.0.0.1:1/")


def test_get_raises_when_the_challenge_survives_the_solve(monkeypatch):
    monkeypatch.setattr(cloudflare_skip, "fetch", fetch_challenged)
    monkeypatch.setattr(cloudflare_skip, "solve", lambda url: CLEARANCE)

    with pytest.raises(cloudflare_skip.ChallengeError):
        cloudflare_skip.get("https://a.example/")


def test_get_skips_the_browser_without_a_challenge(monkeypatch):
    monkeypatch.setattr(cloudflare_skip, "fetch", fetch_passed)
    monkeypatch.setattr(cloudflare_skip, "solve", pytest.fail)

    assert cloudflare_skip.get("https://a.example/").status_code == 200


def test_get_solves_once_then_reuses_the_cached_clearance(monkeypatch):
    solved = []

    def solve(url):
        solved.append(url)
        return CLEARANCE

    def fetch(url, clearance=None, **kwargs):
        return fetch_passed() if clearance else fetch_challenged()

    monkeypatch.setattr(cloudflare_skip, "fetch", fetch)
    monkeypatch.setattr(cloudflare_skip, "solve", solve)

    assert cloudflare_skip.get("https://a.example/").status_code == 200
    assert cloudflare_skip.get("https://a.example/").status_code == 200
    assert solved == ["https://a.example/"]


@pytest.mark.skipif("CI" in os.environ, reason="solves on the live site")
@pytest.mark.parametrize("sitekey", [None, "0x4AAAAAAGXZsO5-kbdi19sE"])
def test_turnstile_token_passes_server_side_verification(sitekey):
    url = "https://cl-skip.tn3w.dev/turnstile"
    token = cloudflare_skip.solve_turnstile(url, sitekey, action="test")
    response = cloudflare_skip.session.post(
        "https://cl-skip.tn3w.dev/turnstile/verify", data={"cf-turnstile-response": token}
    )

    assert response.status_code == 200
    assert "✅ You passed the challenge." in response.text


@posix_only
def test_start_browser_retries_without_sandbox_when_it_is_blocked(tmp_path, monkeypatch):
    browser = tmp_path / "chrome"
    browser.write_text(
        "#!/bin/sh\n"
        'case "$*" in *--no-sandbox*) echo ws://127.0.0.1:1/devtools; sleep 9 ;; esac\n'
        "echo 'FATAL:zygote_host_impl_linux.cc No usable sandbox!'\n"
        "exit 1\n"
    )
    browser.chmod(0o755)
    monkeypatch.setattr(cloudflare_skip, "sandbox_blocked", False)

    process, endpoint = cloudflare_skip.start_browser([str(browser)], tmp_path / "log")
    cloudflare_skip.stop_browser(process)

    assert endpoint == "ws://127.0.0.1:1/devtools"
    assert cloudflare_skip.sandbox_blocked
