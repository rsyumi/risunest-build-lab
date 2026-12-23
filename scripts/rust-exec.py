import argparse, json, os, shutil, subprocess, sys, threading, time
from pathlib import Path

SETUP = ('node', 'rust', 'rust-core', 'rust-check', 'linux-webkit', 'references', 'android', 'android-emulator')
# The Rust gate saves these caches; the names join its cache key and job ID.
CACHES = {
    ('win32', 'rust'): 'windows-app-test-app-build',
    ('win32', 'rust-core'): 'windows-core-core',
    ('win32', 'rust-check'): 'windows-app-check-app-check',
    ('linux', 'rust'): 'linux-linux',
    ('linux', 'rust-core'): 'linux-linux',
    ('linux', 'rust-check'): 'linux-linux',
}
# The gate jobs that save these caches set the profile variables, which are part of the cache key.
WITHOUT_DEBUG = ('windows-app-test-app-build', 'linux-linux')
TIMEOUT_EXIT = 124


def write_env(variable, values):
    with open(os.environ[variable], 'a', encoding='utf-8') as file:
        for key, value in values.items():
            file.write(f'{key}={value}\n')


def write_json(path, value):
    Path(path).write_text(json.dumps(value, indent=1) + '\n', encoding='utf-8')


def read_timeout():
    minutes = float(os.environ.get('EXEC_TIMEOUT') or 60)
    assert 0 < minutes <= 330, 'The timeout must be between 1 and 330 minutes'
    return minutes


def command_plan(args):
    read_timeout()
    setup = [item.strip() for item in (os.environ.get('EXEC_SETUP') or '').split(',') if item.strip()]
    unknown = [item for item in setup if item not in SETUP]
    assert not unknown, f'Unknown setup {unknown}; expected any of {SETUP}'
    rust = [item for item in setup if item.startswith('rust')]
    assert len(rust) < 2, 'Choose one of rust, rust-core and rust-check'
    assert 'linux-webkit' not in setup or sys.platform == 'linux', 'linux-webkit needs the Ubuntu runner'
    android = 'emulator' if 'android-emulator' in setup else 'build' if 'android' in setup else ''
    assert not android or sys.platform == 'linux', 'android needs the Ubuntu runner'
    cache = CACHES[(sys.platform, rust[0])] if rust else ''
    if cache in WITHOUT_DEBUG:
        write_env('GITHUB_ENV', dict(CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0'))
    write_env('GITHUB_OUTPUT', dict(
        node=str('node' in setup or 'references' in setup).lower(),
        references=str('references' in setup).lower(),
        webkit=str('linux-webkit' in setup).lower(),
        android=android,
        cache=cache,
    ))


def stop_tree(process):
    if os.name == 'nt':
        subprocess.run(['taskkill', '/T', '/F', '/PID', str(process.pid)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    else:
        import signal
        os.killpg(process.pid, signal.SIGKILL)


def command_run(args):
    out = Path(args.out).resolve()
    files = out / 'files'
    files.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ)
    script = out / 'command.sh'
    script.write_bytes(env.pop('EXEC_COMMAND').replace('\r\n', '\n').encode('utf-8') + b'\n')
    env['EXEC_OUT'] = files.as_posix()
    seconds = read_timeout() * 60
    lock = threading.Lock()
    combined = open(out / 'output.log', 'wb')

    def copy(source, name):
        with open(out / name, 'wb') as own:
            for line in source:
                own.write(line)
                with lock:
                    combined.write(line)
                    sys.stdout.buffer.write(line)
                    sys.stdout.buffer.flush()

    start = time.monotonic()
    process = subprocess.Popen(
        [shutil.which('bash') or 'bash', '-eo', 'pipefail', script.as_posix()],
        env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=os.name != 'nt',
    )
    readers = [threading.Thread(target=copy, args=item, daemon=True) for item in ((process.stdout, 'stdout.log'), (process.stderr, 'stderr.log'))]
    for reader in readers:
        reader.start()
    timed_out = False
    try:
        code = process.wait(seconds)
    except subprocess.TimeoutExpired:
        timed_out = True
        code = TIMEOUT_EXIT
        stop_tree(process)
    # A background process the command left behind can hold the pipes open.
    for reader in readers:
        reader.join(15)
    elapsed = round(time.monotonic() - start)
    with lock:
        combined.flush()
        write_json(out / 'result.json', dict(
            exit=code, timed_out=timed_out, seconds=elapsed,
            source_commit=os.environ.get('EXPECTED_SOURCE_COMMIT'), snapshot=os.environ.get('SNAPSHOT_SHA'), platform=sys.platform,
        ))
        print(f"::{'notice' if code == 0 else 'error'}::command exit {code} after {elapsed} s{' (stopped at the timeout)' if timed_out else ''}", flush=True)
        os._exit(code if 0 <= code < 256 else 1)


def command_collect(args):
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    base = os.environ['SNAPSHOT_SHA']
    ignore = Path(__file__).with_name('rust-exec.gitignore').resolve()
    index = Path(os.environ['RUNNER_TEMP']) / 'rust-exec-index'
    index.unlink(missing_ok=True)
    env = dict(os.environ, GIT_INDEX_FILE=str(index))

    def git(*arguments):
        options = ['-c', 'core.autocrlf=input', '-c', 'core.safecrlf=false', '-c', 'core.quotePath=false', '-c', f'core.excludesFile={ignore.as_posix()}']
        return subprocess.run(['git', *options, *arguments], env=env, stdout=subprocess.PIPE, check=True).stdout

    git('read-tree', base)
    git('add', '--all', '--', '.')
    scope = ['--cached', '--no-renames', base, '--', '.', ':(exclude).build-lab']
    fields = git('diff', '--raw', '--no-abbrev', '-z', *scope).decode('utf-8').split('\0')
    # Files of the repository that the snapshot leaves out: a build that writes one has not added it.
    absent = {record['path'] for record in json.loads(Path('.build-lab/files.json').read_text(encoding='utf-8'))['excluded']}
    changes, left_out = [], []
    for header, path in zip(fields[0::2], fields[1::2]):
        _, mode, _, blob, status = header.split(' ')
        if mode == '160000' or path in absent:
            left_out.append((path, 'a nested repository' if mode == '160000' else 'the snapshot does not hold the original'))
            continue
        changes.append(dict(path=path, status=status, mode=mode, blob=blob))
    scope += [f':(exclude,literal){path}' for path, _ in left_out]
    (out / 'changes.patch').write_bytes(git('diff', '--binary', '--full-index', *scope))
    write_json(out / 'changes.json', changes)
    print(f'{len(changes)} changed files')
    for change in changes[:200]:
        print(f"  {change['status']} {change['path']}")
    for path, reason in left_out:
        print(f'  left out {path}: {reason}')


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest='name', required=True)
    commands.add_parser('plan')
    for name in ('run', 'collect'):
        commands.add_parser(name).add_argument('--out', required=True)
    args = parser.parse_args()
    dict(plan=command_plan, run=command_run, collect=command_collect)[args.name](args)


if __name__ == '__main__':
    main()
