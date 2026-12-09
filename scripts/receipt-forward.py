#!/usr/bin/env python3
"""Propose a specific Gmail receipt, or queue an explicitly authorized Ramp forward.

Uses only delegated connector credentials. Never reads review.json or Google tokens.
"""
import argparse
import json
import os
from pathlib import Path
import urllib.error
import urllib.parse
import urllib.request


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--config-dir', type=Path, default=Path.home()/'.config/agentive')
    sub = parser.add_subparsers(dest='command', required=True)
    propose = sub.add_parser('propose')
    propose.add_argument('--request', type=Path, required=True)
    propose.add_argument('--key', required=True)
    send = sub.add_parser('send')
    send.add_argument('--action-id', required=True)
    send.add_argument('--decision', type=Path, required=True,
                      help='Saved user_request, reviewed_at and full thread_message_ids; reuse after errors')
    args = parser.parse_args()
    config = args.config_dir/'agent.json'
    if config.stat().st_mode & 0o077:
        parser.error('Credential file must be private (mode 600)')
    settings = json.loads(config.read_text())
    base = settings['base_url'].rstrip('/')
    url = urllib.parse.urlsplit(base)
    if url.scheme != 'https' or url.username or url.password or url.query or url.fragment or url.path:
        parser.error('Connector must be an HTTPS origin')
    headers = {'Authorization':'Bearer '+settings['token'], 'Content-Type':'application/json'}
    if args.command == 'propose':
        path = '/receipt-forwards'
        data = json.loads(args.request.read_text())
        headers['Idempotency-Key'] = args.key
    else:
        import uuid
        action = str(uuid.UUID(args.action_id))
        path = '/actions/'+action+'/forward-receipt'
        data = json.loads(args.decision.read_text())
    request = urllib.request.Request(base+'/api/v1'+path,
                                     json.dumps(data).encode(), headers, method='POST')
    try:
        with urllib.request.build_opener(NoRedirect).open(request, timeout=120) as response:
            result = json.load(response)
    except urllib.error.HTTPError as e:
        parser.exit(1, f'Connector HTTP {e.code}: {e.read(4000).decode(errors="replace")}\n')
    except (urllib.error.URLError, TimeoutError):
        parser.exit(1, 'Outcome uncertain: retry the SAME request/key or saved decision; do not create a second forward.\n')
    print(json.dumps({k:result.get(k) for k in ['id','email_id','kind','status','forward_to','receipt','error']},indent=2))


if __name__ == '__main__':
    main()
