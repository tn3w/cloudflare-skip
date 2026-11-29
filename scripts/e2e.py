import sys

from cloudflare_skip import solve, solve_turnstile

SITE = "https://cl-skip.tn3w.dev"

headless = sys.argv[1:] != ["headful"]

for path in ["/", "/interactive"]:
    cookies = solve(SITE + path, headless)["cookies"]
    print(path, "cf_clearance", cookies["cf_clearance"][:16])

token = solve_turnstile(SITE + "/turnstile", headless=headless)
print("/turnstile token", token[:16])
