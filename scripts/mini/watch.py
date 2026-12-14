#!/usr/bin/python3
"""Process one trusted Mizar release request. Run periodically using launchd."""
import datetime
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path.home() / 'Builds/mizar'
REPO = 'Mieluoxxx/Mizar'
GH = '/opt/homebrew/bin/gh'
REQUEST = re.compile(r'Mizar (v[0-9]+\.[0-9]+\.[0-9]+(?:[.-][0-9A-Za-z.-]+)?) \[mini:([0-9]+)\]')


def api(path):
    return json.loads(subprocess.check_output(
        [GH, 'api', f'repos/{REPO}/{path}'], timeout=30))


def request(release):
    if not release['draft'] or (release.get('author') or {}).get('login') != 'github-actions[bot]':
        return None
    match = REQUEST.fullmatch(release['name'] or '')
    if not match or match[1] != release['tag_name']:
        return None
    tag, run_id = match.groups()
    filename = f'mizar-{tag}-aarch64-apple-darwin.tar.gz'
    if any(item['name'] == filename for item in release['assets']):
        return None
    run = api(f'actions/runs/{run_id}')
    if (run['path'] != '.github/workflows/release.yml' or run['event'] != 'push'
            or run['head_repository']['full_name'] != REPO or run['head_branch'] != tag
            or run['actor']['login'] != REPO.split('/')[0]
            or run['status'] not in ('in_progress', 'queued')):
        return None
    return tag, run['head_sha'], filename


def main():
    os.umask(0o077)
    os.chdir(ROOT)
    drafts = api('releases?per_page=20')
    now = datetime.datetime.now(datetime.timezone.utc).isoformat()
    (ROOT / 'logs/last-check').write_text(now + '\n')
    for release in drafts:
        pending = request(release)
        if not pending:
            continue
        tag, commit, filename = pending
        print(now, 'Building', tag, commit, flush=True)
        with (ROOT / f'logs/{tag}.log').open('w') as log:
            subprocess.run([ROOT / 'bin/build-macos.sh', tag, commit], check=True,
                           stdout=log, stderr=subprocess.STDOUT, timeout=1200)
        # Do not publish a release or replace an existing asset. Bind the upload to this draft ID.
        if request(api(f"releases/{release['id']}")) == pending:
            asset = ROOT / 'dist' / filename
            url = f"https://uploads.github.com/repos/{REPO}/releases/{release['id']}/assets?name={filename}"
            subprocess.run([GH, 'api', '--method', 'POST', url, '--input', asset,
                            '-H', 'Content-Type: application/gzip', '--silent'], check=True, timeout=180)
            print('Uploaded', filename, flush=True)
        return


if __name__ == '__main__':
    if len(sys.argv) != 1:
        sys.exit('No arguments expected')
    main()
