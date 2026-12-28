import sys

from cloudflare_skip import fetch, solve, solve_turnstile

SITE = "https://cl-skip.tn3w.dev"

headless = sys.argv[1:] != ["headful"]


def with_retry(solver, path: str):
    try:
        return solver(SITE + path, headless=headless)
    except TimeoutError as error:
        print(path, error, "- trying once more")
        return solver(SITE + path, headless=headless)


failed = False
for path in ["/", "/interactive"]:
    clearance = with_retry(solve, path)
    status = fetch(SITE + path, clearance).status_code
    print(path, clearance["cookies"]["cf_clearance"][:16], "replayed with", status)
    failed |= status != 200

token = with_retry(solve_turnstile, "/turnstile")
print("/turnstile token", token[:16])
sys.exit(failed)
