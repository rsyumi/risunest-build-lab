import argparse, json, os, re, subprocess, sys, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROUND = re.compile(r'[0-9a-z-]{1,40}')
SHA = re.compile(r'[0-9a-f]{40}')


def git(*arguments, check=True):
    return subprocess.run(['git', *arguments], check=check, capture_output=True, text=True, encoding='utf-8')


def append(variable, **values):
    with open(os.environ[variable], 'a', encoding='utf-8') as file:
        for key, value in values.items():
            file.write(f'{key}={value}\n')


def read_request(ref):
    if git('fetch', '-q', '--depth=1', 'origin', f'refs/heads/{ref}', check=False).returncode:
        return None
    return json.loads(git('show', 'FETCH_HEAD:request.json').stdout)


def next_request(ref, idle):
    seen = Path(os.environ['RUNNER_TEMP']) / 'session-round'
    last = seen.read_text(encoding='utf-8') if seen.exists() else ''
    end = time.monotonic() + idle * 60
    while time.monotonic() < end:
        request = read_request(ref)
        if request and request['round'] != last:
            assert ROUND.fullmatch(request['round']), 'Invalid round'
            seen.write_text(request['round'], encoding='utf-8')
            return request
        time.sleep(5)
    print(f'no command for {idle} minutes')
    return None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--ref', required=True)
    parser.add_argument('--idle', type=float, required=True)
    args = parser.parse_args()
    request = next_request(args.ref, args.idle)
    if not request or not request.get('command'):
        append('GITHUB_ENV', SESSION_OVER='1')
        return
    append('GITHUB_OUTPUT', round=request['round'])
    out = Path(os.environ['GITHUB_WORKSPACE']) / 'rounds' / request['round']
    out.mkdir(parents=True, exist_ok=True)
    try:
        code = run_round(request, out)
    except Exception as error:
        code = 125
        detail = getattr(error, 'stderr', None) or ''
        (out / 'output.log').write_text(f'the round did not start: {error}\n{detail}\n', encoding='utf-8')
        (out / 'result.json').write_text(json.dumps(dict(exit=code, seconds=0)), encoding='utf-8')
    print(f"round {request['round']}: exit {code}")


def run_round(request, out):
    source, commit = request['source_sha'], request['expected_source_commit']
    assert SHA.fullmatch(source) and SHA.fullmatch(commit), 'Full commit SHAs are needed'
    if git('rev-parse', 'HEAD').stdout.strip() != source:
        git('fetch', '-q', '--depth=1', 'origin', source)
        git('checkout', '-q', '--force', '--detach', source)
    record = json.loads(git('show', 'HEAD:.build-lab/source.json').stdout)
    assert record['source_commit'] == commit, 'The snapshot belongs to another commit'
    env = dict(os.environ, SNAPSHOT_SHA=source, EXPECTED_SOURCE_COMMIT=commit, EXEC_COMMAND=request['command'], EXEC_TIMEOUT=str(request.get('timeout') or 60))
    return subprocess.run([sys.executable, HERE / 'rust-exec.py', 'run', '--out', out], env=env).returncode


if __name__ == '__main__':
    main()
