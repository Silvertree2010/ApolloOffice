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


def fault_dockerfile(image, fragment, statuses):
    # Only the download endpoint is replaced in the actual fnm shell block.
    # Run a loopback server and the block in one RUN, with no external network.
    program = """import http.server, subprocess, sys, threading
requests = []
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        requests.append(self.headers.get('Cache-Control'))
        status = STATUSES[min(len(requests)-1, len(STATUSES)-1)]
        self.send_response(status)
        self.end_headers()
        if status == 200:
            self.wfile.write(b'not the pinned fnm archive')
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
shell = FRAGMENT.replace(URL, 'http://127.0.0.1:%d/$asset' % server.server_port)
try:
    result = subprocess.run(['/bin/sh', '-c', shell], timeout=30)
finally:
    server.shutdown()
    server.server_close()
print('APOLLO_FNM_FIXTURE_REQUESTS ' + repr(requests), flush=True)
if requests != ([None, 'no-cache'] if len(STATUSES) == 2 else [None]):
    sys.exit(97)
sys.exit(result.returncode)
"""
    program = (program.replace('STATUSES', repr(statuses))
               .replace('FRAGMENT', repr(fragment))
               .replace('URL', repr(FNM_URL)))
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
            for label in ('404', '200', '618-618', '618-200')]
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
            assert 'worker image build failed; existing container preserved' in result.stderr
            assert worker_state(fixture) == before
            assert worker_state(name) == original
            assert docker('image', 'inspect', tag, check=False).returncode != 0
            print(f'F16 Docker failed build: HTTP {statuses}, preserved worker, '
                  f'{time.monotonic()-started:.3f}s', flush=True)
    finally:
        docker('rm', '-f', fixture, check=False)
        docker('volume', 'rm', fixture+'-work', fixture+'-cargo',
               fixture+'-npm-downloads', check=False)
        for tag in tags:
            docker('image', 'rm', tag, check=False)


if __name__ == '__main__':
    run_acceptance()
