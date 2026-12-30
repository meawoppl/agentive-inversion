#!/usr/bin/env python3
"""Use the hosted Calendar connector and the private agent connection, never Google tokens."""
import argparse
import json
import os
from pathlib import Path
import urllib.parse
import urllib.request


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("list", "get", "write"):
        p = sub.add_parser(name)
        if name != "write":
            p.add_argument("--account", required=True)
        if name == "get":
            p.add_argument("--calendar", required=True)
            p.add_argument("--event", required=True)
        if name == "write":
            p.add_argument("--input", type=Path, required=True)
            p.add_argument("--key", required=True, help="Stable operation key; reuse after errors")
    args = parser.parse_args()
    config_path = Path(os.environ.get("AGENTIVE_CONFIG_DIR", Path.home()/".config/agentive"))/"agent.json"
    if config_path.stat().st_mode & 0o077:
        parser.error("agent.json must be private (0600)")
    config = json.loads(config_path.read_text())
    origin = config["base_url"].rstrip("/")
    u = urllib.parse.urlsplit(origin)
    if u.scheme != "https" or u.username or u.password or u.query or u.fragment or u.path:
        parser.error("Expected an HTTPS connector origin")
    headers = {"Authorization": "Bearer " + config["token"], "Content-Type": "application/json"}
    data = None
    if args.command == "write":
        path = "/calendar/event"
        data = json.dumps(json.loads(args.input.read_text())).encode()
        headers["Idempotency-Key"] = args.key
    else:
        query = {"account_id": args.account}
        path = "/calendar/calendars"
        if args.command == "get":
            path = "/calendar/event"
            query.update(calendar_id=args.calendar, event_id=args.event)
        path += "?" + urllib.parse.urlencode(query)
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *args, **kwargs):
            return None
    request = urllib.request.Request(origin+"/api/v1"+path, data=data, headers=headers)
    try:
        with urllib.request.build_opener(NoRedirect).open(request, timeout=120) as r:
            print(json.dumps(json.load(r), indent=2))
    except urllib.error.HTTPError as e:
        parser.exit(1, f"Connector HTTP {e.code}: {e.read(4000).decode(errors='replace')}\n")


if __name__ == "__main__":
    main()
