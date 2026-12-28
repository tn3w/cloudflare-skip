"""Fetch a URL through Cloudflare: python -m cloudflare_skip <url>."""

import argparse
import sys

from cloudflare_skip import get, solve_turnstile


def main() -> None:
    parser = argparse.ArgumentParser(prog="cloudflare-skip", description=__doc__)
    parser.add_argument("url")
    parser.add_argument("--turnstile", action="store_true", help="print a widget token")
    parser.add_argument("--sitekey", help="render this widget instead of the page's")
    parser.add_argument("--action", help="action passed to turnstile.render")
    arguments = parser.parse_args()
    if arguments.turnstile or arguments.sitekey:
        options = {"action": arguments.action} if arguments.action else {}
        print(solve_turnstile(arguments.url, arguments.sitekey, **options))
        return

    response = get(arguments.url)
    # Windows consoles default to a legacy encoding that most pages do not fit in.
    sys.stdout.reconfigure(encoding="utf-8")
    print(response.text)
    print(response.status_code, file=sys.stderr)
    raise SystemExit(response.status_code >= 400)


if __name__ == "__main__":
    main()
