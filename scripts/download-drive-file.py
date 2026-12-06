#!/usr/bin/env python3
"""Download a binary Drive file with an existing delegated connector credential."""
import argparse
import json
import os
from pathlib import Path
import re
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import uuid


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--account-id', required=True, type=uuid.UUID)
    parser.add_argument('--file-id', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    if not re.fullmatch(r'[A-Za-z0-9_-]{1,256}', args.file_id):
        parser.error('Use a Drive file ID, not a URL')
    config = Path(os.environ.get('AGENTIVE_CONFIG_DIR', Path.home() / '.config/agentive')) / 'agent.json'
    if config.stat().st_mode & 0o077:
        parser.error('Agent credential file must have mode 600')
    settings = json.loads(config.read_text())
    base = settings['base_url'].rstrip('/')
    url = urllib.parse.urlsplit(base)
    if url.scheme != 'https' or url.username or url.password or url.query or url.fragment or url.path:
        parser.error('Connector base_url must be an HTTPS origin')
    req = urllib.request.Request(
        base + '/api/v1/drive/files/' + args.file_id + '/content?' +
        urllib.parse.urlencode({'account_id': args.account_id}),
        headers={'Authorization': 'Bearer ' + settings['token'], 'Accept': 'application/octet-stream'},
    )
    temp = None
    try:
        with urllib.request.build_opener(NoRedirect).open(req, timeout=210) as response:
            if response.headers.get_content_type() != 'application/octet-stream':
                raise ValueError('Unexpected response type; no file saved')
            expected = response.headers.get('Content-Length')
            with tempfile.NamedTemporaryFile(dir=args.output.parent, prefix='.drive-', delete=False) as output:
                temp = Path(output.name)
                count = 0
                while chunk := response.read(65536):
                    count += len(chunk)
                    if count > 128 * 1024 * 1024:
                        raise ValueError('Download exceeds 128 MiB')
                    output.write(chunk)
                if expected is not None and count != int(expected):
                    raise ValueError('Incomplete download; no file saved')
            temp.replace(args.output)
            temp = None
        print(f'Saved {count} bytes to {args.output}')
    except urllib.error.HTTPError as error:
        # Connector JSON errors are sanitized server-side; do not print arbitrary bodies.
        try:
            detail = json.loads(error.read(16384)).get('error', 'Download failed')
        except (ValueError, AttributeError):
            detail = 'Download failed'
        parser.exit(1, f'Connector HTTP {error.code}: {detail}\n')
    finally:
        if temp is not None:
            temp.unlink(missing_ok=True)


if __name__ == '__main__':
    main()
