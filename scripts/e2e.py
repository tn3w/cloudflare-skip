import sys

from cloudflare_skip import solve, solve_turnstile

SITE = "https://cl-skip.tn3w.dev"

headless = sys.argv[1:] != ["headful"]


def with_retry(solver, path: str):
    try:
        return solver(SITE + path, headless=headless)
    except TimeoutError as error:
        print(path, error, "- trying once more")
        return solver(SITE + path, headless=headless)


for path in ["/", "/interactive"]:
    cookies = with_retry(solve, path)["cookies"]
    print(path, "cf_clearance", cookies["cf_clearance"][:16])

token = with_retry(solve_turnstile, "/turnstile")
print("/turnstile token", token[:16])
