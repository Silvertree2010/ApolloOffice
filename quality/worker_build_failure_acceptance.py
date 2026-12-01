"""F16: exercise the real Docker build failure guard with local HTTP fixtures."""
import json
import os
from pathlib import Path
import re
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
FNM_URL = 'https://github.com/Schniz/fnm/releases/download/v1.39.0/$asset'


def docker(*args, check=True):
    return subprocess.run(['docker', *args], text=True, capture_output=True,
                          check=check, timeout=90)


def worker_state(name):
    value = json.loads(docker('inspect', name).stdout)[0]
    return (value['Id'], value['Image'], value['State']['Running'])


def production_fragments():
    source = (ROOT / 'src/sh.rs').read_text(encoding='utf-8')
    dockerfiles = re.findall(r'pub const DF: &str = r#"(.*?)"#;', source, re.S)
    wrappers = re.findall(r'pub fn dkup\(h: &Ho, cpu: i64\) -> String \{.*?r#"(.*?)"#,',
                          source, re.S)
    if len(dockerfiles) != 1 or len(wrappers) != 1:
        raise RuntimeError('Expected exactly one production Dockerfile and wrapper')
    fragment = dockerfiles[0].split('# Pin and verify fnm without changing the existing pinned Node/npm toolchain.\n', 1)[1]
    fragment = fragment.split('\nENV FNM_DIR=', 1)[0]
    if not fragment.startswith('RUN ') or fragment.count(FNM_URL) != 1:
        raise RuntimeError('Unexpected fnm production block')
    return fragment.removeprefix('RUN '), wrappers[0]


def fault_dockerfile(image, fragment, statuses, valid_archive=False):
    # Run the production shell block in an isolated RUN. Negative cases keep
    # the production pins. The positive control uses a fixture-only checksum
    # for a fresh ZIP made from the already installed, verified fnm binary.
    program = """import hashlib, http.server, io, os, re, subprocess, sys, threading, urllib.parse, zipfile
requests = []
paths = []
body = b'not the pinned fnm archive'
shell = FRAGMENT
if __FIXTURE_VALID_ARCHIVE__:
    path = '/usr/local/bin/fnm'
    with open(path, 'rb') as binary:
        verified_binary = binary.read()
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, 'w', compression=zipfile.ZIP_DEFLATED) as archive:
        archive.writestr('fnm', verified_binary)
    body = buffer.getvalue()
    digest = hashlib.sha256(body).hexdigest()
    shell, count = re.subn(r'checksum=[0-9a-f]{64}', 'checksum=' + digest, shell)
    if count != 2:
        sys.exit(96)
    os.unlink(path)
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        requests.append(self.headers.get('Cache-Control'))
        paths.append(urllib.parse.urlsplit(self.path))
        status = STATUSES[min(len(requests)-1, len(STATUSES)-1)]
        self.send_response(status)
        self.end_headers()
        if status == 200:
            self.wfile.write(body)
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
shell = shell.replace(URL, 'http://127.0.0.1:%d/$asset' % server.server_port)
try:
    result = subprocess.run(['/bin/sh', '-c', shell], timeout=30)
finally:
    server.shutdown()
    server.server_close()
print('APOLLO_FNM_FIXTURE_REQUESTS ' + repr(requests), flush=True)
if requests != ([None, 'no-cache'] if len(STATUSES) == 2 else [None]):
    sys.exit(97)
if paths[0].query or paths[0].path not in ('/fnm-linux.zip', '/fnm-arm64.zip'):
    sys.exit(95)
if len(STATUSES) == 2:
    if paths[1].path != paths[0].path or not re.fullmatch(r'apollo_refresh=[0-9]+', paths[1].query):
        sys.exit(94)
    print('APOLLO_FNM_FIXTURE_FRESH_URL', flush=True)
if __FIXTURE_VALID_ARCHIVE__ and result.returncode == 0:
    with open(path, 'rb') as binary:
        if binary.read() != verified_binary:
            sys.exit(98)
    if not os.access(path, os.X_OK) or os.path.exists('/tmp/fnm.zip'):
        sys.exit(99)
    print('APOLLO_FNM_VALID_ARCHIVE_INSTALLED', flush=True)
sys.exit(result.returncode)
"""
    # Bind fixture inputs as Python literals instead of replacing arbitrary
    # substrings in executable code (including diagnostic marker names).
    program = '\n'.join((
        f'STATUSES = {statuses!r}',
        f'__FIXTURE_VALID_ARCHIVE__ = {valid_archive!r}',
        f'FRAGMENT = {fragment!r}',
        f'URL = {FNM_URL!r}',
        program,
    ))
    compile(program, '<fnm Docker fixture>', 'exec')
    return f'FROM {image}\nRUN ' + json.dumps(['python3', '-c', program]) + '\n'


def run_acceptance():
    name = os.environ.get('APOLLO_OFFICE_CONTAINER', '')
    if (os.environ.get('APOLLO_OFFICE_REAL_DOCKER') != '1' or
            not re.fullmatch(r'apollo-ci-[0-9]+-[0-9]+', name)):
        raise SystemExit('Requires explicitly authorized disposable CI Docker worker')
    original = worker_state(name)
    assert original[2], 'Normal acceptance worker must still be running'
    image = docker('inspect', '-f', '{{.Config.Image}}', name).stdout.strip()
    if not re.fullmatch(r'apollo-office-build:[0-9a-f]{10}', image):
        raise RuntimeError('Unexpected production worker image tag')
    assert docker('image', 'inspect', '-f', '{{.Id}}', image).stdout.strip() == original[1]
    fragment, wrapper = production_fragments()
    fixture = name + '-build-failure'
    tags = [f'apollo-office-ci-failure:{name}-{label}'
            for label in ('404', '200', '618-618', '618-200', '618-valid')]
    if docker('inspect', fixture, check=False).returncode == 0:
        raise RuntimeError('Fixture container already exists')
    for tag in tags:
        if docker('image', 'inspect', tag, check=False).returncode == 0:
            raise RuntimeError('Fixture image already exists')
    try:
        docker('run', '-d', '--init', '--network', 'none', '--name', fixture,
               image, 'sleep', 'infinity')
        before = worker_state(fixture)
        assert before[2]
        for statuses, tag, marker in (
                ([404], tags[0], 'APOLLO_FNM_DOWNLOAD_FAILED curl=22 http=404'),
                ([200], tags[1], 'APOLLO_FNM_CHECKSUM_FAILED'),
                ([618, 618], tags[2], 'APOLLO_FNM_DOWNLOAD_FAILED curl=22 http=618'),
                ([618, 200], tags[3], 'APOLLO_FNM_CHECKSUM_FAILED')):
            df = fault_dockerfile(image, fragment, statuses)
            shell = wrapper.format('fixture', ct=fixture, im=tag, DF=df,
                                   cpu=1, work=fixture+'-work', cargo=fixture+'-cargo',
                                   npm=fixture+'-npm-downloads')
            command = 'BUILDKIT_PROGRESS=plain docker build -t '
            assert shell.count(command) == 1
            shell = shell.replace(command, 'BUILDKIT_PROGRESS=plain docker build --network=none -t ', 1)
            started = time.monotonic()
            result = subprocess.run(['bash', '-s'], input=shell, text=True,
                                    capture_output=True, timeout=90)
            assert result.returncode == 4, (result.returncode, result.stdout, result.stderr)
            # A real output line must end with the diagnostic; the echoed RUN
            # instruction itself is not evidence that the branch was executed.
            assert any(line.rstrip().endswith(marker)
                       for line in result.stdout.splitlines()), result.stdout
            expected = [None, 'no-cache'] if len(statuses) == 2 else [None]
            assert any(line.rstrip().endswith('APOLLO_FNM_FIXTURE_REQUESTS ' + repr(expected))
                       for line in result.stdout.splitlines()), result.stdout
            assert any(line.rstrip().endswith('APOLLO_FNM_REFRESH_618')
                       for line in result.stdout.splitlines()) == (len(statuses) == 2)
            assert any(line.rstrip().endswith('APOLLO_FNM_FIXTURE_FRESH_URL')
                       for line in result.stdout.splitlines()) == (len(statuses) == 2)
            assert 'worker image build failed; existing container preserved' in result.stderr
            assert worker_state(fixture) == before
            assert worker_state(name) == original
            assert docker('image', 'inspect', tag, check=False).returncode != 0
            print(f'F16 Docker failed build: HTTP {statuses}, preserved worker, '
                  f'{time.monotonic()-started:.3f}s', flush=True)
        # Successful build only: do not run the replacement wrapper, whose
        # success path would intentionally change the fixture container.
        tag = tags[4]
        df = fault_dockerfile(image, fragment, [618, 200], valid_archive=True)
        started = time.monotonic()
        result = subprocess.run(['docker', 'build', '--progress=plain',
                                 '--network=none', '-t', tag, '-'],
                                input=df, text=True, capture_output=True, timeout=90)
        output = result.stdout + '\n' + result.stderr
        assert result.returncode == 0, output
        for marker in ('APOLLO_FNM_REFRESH_618',
                       'APOLLO_FNM_FIXTURE_FRESH_URL',
                       "APOLLO_FNM_FIXTURE_REQUESTS [None, 'no-cache']",
                       'APOLLO_FNM_VALID_ARCHIVE_INSTALLED'):
            assert any(line.rstrip().endswith(marker) for line in output.splitlines()), output
        assert docker('image', 'inspect', tag).returncode == 0
        assert worker_state(fixture) == before
        assert worker_state(name) == original
        print(f'F16 Docker recovery: HTTP [618, 200], valid fixture archive installed, '
              f'{time.monotonic()-started:.3f}s', flush=True)
    finally:
        docker('rm', '-f', fixture, check=False)
        docker('volume', 'rm', fixture+'-work', fixture+'-cargo',
               fixture+'-npm-downloads', check=False)
        for tag in tags:
            docker('image', 'rm', tag, check=False)


if __name__ == '__main__':
    run_acceptance()
