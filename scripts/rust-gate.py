import argparse, hashlib, io, json, os, re, shutil, signal, subprocess, sys, tarfile, threading, time, tomllib, urllib.request
from pathlib import Path

SHA = re.compile(r'^[0-9a-f]{40}$')
LIBTEST = re.compile(r'^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out')
LIBTEST_RUNNING = re.compile(r'^running \d+ tests?\s*$')
LIBTEST_NAME = re.compile(r'^test (\S+) \.\.\. ')
LIBTEST_FAILED = re.compile(r'^test (\S+) \.\.\. FAILED\s*$', re.M)
LIBTEST_STARTED = re.compile(r'^test (\S+) \.\.\.', re.M)
LIBTEST_ENDED = re.compile(r'^test (\S+) \.\.\. (ok|FAILED|ignored)', re.M)
LIBTEST_FAILURES = re.compile(r'^failures:\r?\n((?:    \S+\r?\n)+)', re.M)
DEFAULT_TEST_SECONDS = 0.12
TEST_STALL_SECONDS = 600
CARGO_BINARY = re.compile(r'^\s+(?:Running|Doc-tests) ')
WARNINGS = re.compile(r'^warning: .* generated (\d+) warnings?', re.M)
COMPILE_ERROR = re.compile(r'^error(?:\[E\d+\])?: ', re.M)
SVELTE = re.compile(r'svelte-check found (\d+) errors? and (\d+) warnings?')
NODE = re.compile(r'^(?:ℹ|#) (tests|suites|pass|fail|cancelled|skipped|todo) (\d+)\s*$', re.M)
NODE_FAILED = re.compile(r'^✖ (.+?)(?: \(\d[\d.]*m?s\))?\s*$', re.M)
BOUNDARY = re.compile(r'^Native persistence (\S+): passed', re.M)


def workspace():
    return Path(os.environ.get('GITHUB_WORKSPACE') or os.getcwd())


def results_dir():
    return Path(os.environ.get('GATE_RESULTS') or workspace() / 'gate/results')


def logs_dir():
    return Path(os.environ.get('GATE_LOGS') or workspace() / 'gate/logs')


def slug(text):
    return re.sub(r'[^A-Za-z0-9._-]+', '-', text).strip('-')


def append(job, record):
    folder = results_dir()
    folder.mkdir(parents=True, exist_ok=True)
    with open(folder / f'{job}.jsonl', 'a', encoding='utf-8') as file:
        file.write(json.dumps(record) + '\n')
    counts = ', '.join(f'{key} {value}' for key, value in record.get('counts', {}).items())
    print(f"::{'notice' if record['ok'] else 'error'}::{record['label']}: {'pass' if record['ok'] else 'FAIL'} (exit {record['exit']}, {record['seconds']} s{', ' + counts if counts else ''})", flush=True)


def stop_tree(process):
    if os.name == 'nt':
        subprocess.run(['taskkill', '/PID', str(process.pid), '/T', '/F'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    else:
        os.killpg(process.pid, signal.SIGKILL)


def stream(command, log, cwd=None, env=None, direct=False, stall=None):
    log.parent.mkdir(parents=True, exist_ok=True)
    if not direct:
        command = [shutil.which('bash') or 'bash', '-c', 'exec "$@"', 'gate', *command]
    environment = dict(os.environ if env is None else env)
    start = time.monotonic()
    with open(log, 'wb') as out:
        process = subprocess.Popen(command, cwd=cwd, env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=os.name != 'nt')
        last, stalled, done = [time.monotonic()], [], threading.Event()

        def watch():
            while not done.wait(min(5, stall)):
                if time.monotonic() - last[0] >= stall:
                    stalled.append(True)
                    stop_tree(process)
                    return

        if stall:
            threading.Thread(target=watch, daemon=True).start()
        while chunk := process.stdout.read1(65536):
            last[0] = time.monotonic()
            sys.stdout.buffer.write(chunk)
            sys.stdout.flush()
            out.write(chunk)
        code = process.wait()
        done.set()
        if stalled:
            message = f'\n[gate] stopped: no output for {stall} s\n'.encode()
            sys.stdout.buffer.write(message)
            sys.stdout.flush()
            out.write(message)
            code = code or 1
    return code, round(time.monotonic() - start), log.read_text(encoding='utf-8', errors='replace')


def parse_libtest(text):
    counts = dict(passed=0, failed=0, ignored=0, filtered=0, suites=0)
    children, open_suites = [], []
    for line in text.splitlines():
        if CARGO_BINARY.match(line):
            open_suites = []
        elif LIBTEST_RUNNING.match(line):
            open_suites.append(None)
        elif (name := LIBTEST_NAME.match(line)) and len(open_suites) > 1 and open_suites[-1] is None:
            open_suites[-1] = name[1]
        elif match := LIBTEST.match(line):
            nested = len(open_suites) > 1
            name = open_suites.pop() if open_suites else None
            if nested:
                children.append(dict(name=name, ok=match[1] == 'ok' and match[3] == '0'))
                continue
            counts['suites'] += 1
            counts['passed'] += int(match[2])
            counts['failed'] += int(match[3])
            counts['ignored'] += int(match[4])
            counts['filtered'] += int(match[6])
    failures = list(dict.fromkeys(LIBTEST_FAILED.findall(text) + [name.strip() for block in LIBTEST_FAILURES.findall(text) for name in block.splitlines()]))
    if children:
        counts['child_runs'] = len(children)
    return counts, failures, children


def parse_vitest(report):
    data = json.loads(Path(report).read_text(encoding='utf-8'))
    counts = dict(passed=data.get('numPassedTests', 0), failed=data.get('numFailedTests', 0), skipped=data.get('numPendingTests', 0), todo=data.get('numTodoTests', 0), files=len(data.get('testResults', [])))
    failures = []
    for suite in data.get('testResults', []):
        names = [result.get('fullName') for result in suite.get('assertionResults', []) if result.get('status') == 'failed']
        if suite.get('status') == 'failed' and not names:
            names = [f"{suite.get('name')} (file)"]
        failures += names
    return counts, failures, data.get('success') is True


def classify(kind, code, text, report=None, expect=None):
    counts, failures, ok, children = {}, [], code == 0, []
    if kind == 'cargo':
        counts, failures, children = parse_libtest(text)
        ok = ok and counts['suites'] > 0 and counts['failed'] == 0 and counts['passed'] > 0 and all(child['ok'] for child in children) and not COMPILE_ERROR.search(text)
    elif kind == 'check':
        counts = dict(warnings=sum(int(value) for value in WARNINGS.findall(text)), errors=len(COMPILE_ERROR.findall(text)))
        ok = ok and counts['errors'] == 0
    elif kind == 'svelte':
        found = SVELTE.findall(text)
        counts = dict(errors=sum(int(errors) for errors, _ in found), warnings=sum(int(warnings) for _, warnings in found))
        ok = ok and bool(found) and counts['errors'] == 0
    elif kind == 'vitest':
        try:
            counts, failures, success = parse_vitest(report)
        except (OSError, ValueError) as error:
            counts, success = {}, False
            failures = [f'no JSON report: {type(error).__name__}']
        ok = ok and success and counts.get('failed', 1) == 0 and counts.get('passed', 0) > 0
    elif kind == 'node':
        values = {}
        for key, value in NODE.findall(text):
            values[key] = int(value)
        counts = {key: values.get(key, 0) for key in ('tests', 'pass', 'fail', 'cancelled', 'skipped', 'todo')}
        tail = text.split('failing tests:', 1)[1] if 'failing tests:' in text else ''
        failures = NODE_FAILED.findall(tail)
        ok = ok and counts['tests'] > 0 and counts['fail'] == 0 and counts['cancelled'] == 0
    elif kind == 'probes':
        summary = [json.loads(line) for line in text.splitlines() if line.startswith('{"summary":true')]
        counts = dict(passed=summary[-1]['passed'], failed=summary[-1]['failed']) if summary else {}
        ok = ok and bool(summary) and counts['failed'] == 0 and counts['passed'] > 0
    elif kind == 'boundary':
        phases = BOUNDARY.findall(text)
        counts = dict(phases=len(phases))
        ok = ok and len(phases) > 0
    if expect is not None:
        total = counts.get('passed', 0) + counts.get('failed', 0) + counts.get('ignored', 0)
        counts['expected'] = expect
        ok = ok and total == expect
    return counts, failures[:40], ok, children


def command_verify(args):
    ref, sha, commit = os.environ.get('GITHUB_REF'), os.environ.get('SNAPSHOT_SHA', ''), os.environ.get('EXPECTED_SOURCE_COMMIT', '')
    assert ref == 'refs/heads/main', 'Expected the main control branch'
    assert SHA.match(sha) and SHA.match(commit), 'Expected full snapshot and source commit SHAs'
    head = subprocess.check_output(['git', '-C', args.source, 'rev-parse', 'HEAD'], text=True).strip()
    assert head == sha, 'Snapshot checkout did not match the requested SHA'
    metadata = json.loads(subprocess.check_output(['node', str(Path(args.control) / 'scripts/verify-snapshot.mjs'), args.source, 'sync'], text=True))
    assert metadata['source_commit'] == commit, 'Verified snapshot does not match the expected RisuNest commit'
    print(f"snapshot {sha} source {metadata['source_commit']} tree {metadata['source_tree']} rules {metadata['exclusion_rules_version']}")


def command_exec(args):
    command = args.command[1:] if args.command[:1] == ['--'] else args.command
    log = logs_dir() / f'{args.job}-{slug(args.label)}.log'
    env = dict(os.environ)
    for item in args.env:
        key, value = item.split('=', 1)
        env[key] = value
    code, seconds, text = stream(command, log, env=env, direct=args.direct, stall=TEST_STALL_SECONDS if args.kind == 'cargo' else None)
    counts, failures, ok, children = classify(args.kind, code, text, args.report, args.expect)
    append(args.job, dict(job=args.job, label=args.label, kind=args.kind, exit=code, ok=ok, seconds=seconds, counts=counts, failures=failures, child_runs=children))
    return 0 if ok else 1


def find_test_executable(lines):
    found = []
    for line in lines:
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if message.get('reason') == 'compiler-artifact' and message.get('profile', {}).get('test') and message.get('target', {}).get('name') == 'risunest_lib' and message.get('executable'):
            found.append(message['executable'])
    assert len(found) == 1, f'Expected one app library test executable, found {found}'
    return Path(found[0])


def list_tests(executable, cwd, ignored=False):
    output = subprocess.check_output([str(executable), '--list', '--format', 'terse', *(['--ignored'] if ignored else [])], cwd=cwd, text=True, encoding='utf-8')
    names = [line[:-len(': test')] for line in output.splitlines() if line.endswith(': test')]
    assert len(names) == len(set(names)), 'Duplicate test names'
    return sorted(names)


def partition(names, shards, seconds=None, ignored=()):
    seconds = seconds or {}
    skipped = set(ignored)

    def cost(name):
        return 0.0 if name in skipped else seconds.get(name, DEFAULT_TEST_SECONDS)

    def cluster(split):
        groups = {}
        for name in names:
            module = name.rsplit('::', 1)[0] + '::' if '::' in name else name
            groups.setdefault(name if module in split else module, []).append(name)
        owner = {name: key for key, members in groups.items() for name in members}
        parent = {key: key for key in groups}

        def find(key):
            while parent[key] != key:
                parent[key] = parent[parent[key]]
                key = parent[key]
            return key

        for key in groups:
            for name in names:
                if key in name and owner[name] != key:
                    parent[find(key)] = find(owner[name])
        clusters = {}
        for key in groups:
            clusters.setdefault(find(key), []).append(key)
        return groups, clusters

    share = sum(cost(name) for name in names) / shards
    split = set()
    groups, clusters = cluster(split)
    while True:
        heavy = {key for keys in clusters.values() if len(keys) > 1 and sum(cost(name) for key in keys for name in groups[key]) > share / 2
                 for key in keys if key.endswith('::') and any(key in other and key != other for other in keys)}
        if not heavy:
            break
        split |= heavy
        groups, clusters = cluster(split)
    weight = {key: sum(cost(name) for name in members) for key, members in groups.items()}
    bins = [dict(filters=[], count=0, seconds=0.0) for _ in range(shards)]
    for keys in sorted(clusters.values(), key=lambda keys: (-sum(weight[key] for key in keys), keys[0])):
        target = min(bins, key=lambda item: (item['seconds'], item['count']))
        target['filters'] += sorted(keys)
        target['count'] += sum(len(groups[key]) for key in keys)
        target['seconds'] += sum(weight[key] for key in keys)
    for item in bins:
        item['filters'].sort()
        item['seconds'] = round(item['seconds'])
    for name in names:
        matched = [index for index, item in enumerate(bins) if any(key in name for key in item['filters'])]
        assert len(matched) == 1, f'{name} matches shards {matched}'
    assert sum(item['count'] for item in bins) == len(names)
    return bins


def command_build(args):
    command = args.command[1:] if args.command[:1] == ['--'] else args.command
    log = logs_dir() / f'{args.job}-build.log'
    log.parent.mkdir(parents=True, exist_ok=True)
    start = time.monotonic()
    process = subprocess.Popen([shutil.which(command[0]) or command[0], *command[1:]], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    lines = []
    reader = threading.Thread(target=lambda: lines.extend(line.decode('utf-8', 'replace') for line in process.stdout))
    reader.start()
    with open(log, 'wb') as out:
        for line in process.stderr:
            sys.stdout.buffer.write(line)
            sys.stdout.flush()
            out.write(line)
    code = process.wait()
    reader.join()
    seconds = round(time.monotonic() - start)
    text = log.read_text(encoding='utf-8', errors='replace')
    counts, _, ok, _ = classify('check', code, text)
    append(args.job, dict(job=args.job, label='app test build', kind='check', exit=code, ok=ok, seconds=seconds, counts=counts, failures=[]))
    if not ok:
        return 1
    executable = find_test_executable(lines)
    names = list_tests(executable, os.getcwd())
    ignored = list_tests(executable, os.getcwd(), ignored=True)
    times = Path(__file__).with_name(args.times)
    bins = partition(names, args.shards, json.loads(times.read_text(encoding='utf-8')) if times.exists() else {}, ignored)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    shutil.copy2(executable, out / executable.name)
    target = Path(os.environ['CARGO_TARGET_DIR']).resolve()
    plan = dict(executable=executable.resolve().relative_to(target).as_posix(), listed=len(names), ignored=len(ignored), shards=bins)
    (out / 'plan.json').write_text(json.dumps(plan, indent=1) + '\n', encoding='utf-8')
    (out / 'tests.txt').write_text('\n'.join(names) + '\n', encoding='utf-8')
    (out / 'ignored.txt').write_text('\n'.join(ignored) + '\n', encoding='utf-8')
    append(args.job, dict(job=args.job, label='app test inventory', kind='inventory', exit=0, ok=True, seconds=0, counts=dict(listed=len(names), ignored=len(ignored), shards=len(bins), largest=max(item['count'] for item in bins), estimated_seconds=max(item['seconds'] for item in bins)), failures=[]))
    return 0


def place_executable(binary):
    plan = json.loads((Path(binary) / 'plan.json').read_text(encoding='utf-8'))
    executable = Path(os.environ['CARGO_TARGET_DIR']) / plan['executable']
    executable.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(Path(binary) / executable.name, executable)
    # Artifacts lose the executable bit.
    executable.chmod(0o755)
    return plan, executable


def test_environment():
    env = dict(os.environ)
    temp = Path(os.environ.get('RUNNER_TEMP') or workspace()) / 'app-tests'
    temp.mkdir(parents=True, exist_ok=True)
    if os.name == 'nt':
        env['TEMP'] = env['TMP'] = str(temp)
    env['CARGO_MANIFEST_DIR'] = os.getcwd()
    env['CARGO_PKG_NAME'] = 'risunest'
    env['CARGO_CRATE_NAME'] = 'risunest_lib'
    env['RUST_TEST_THREADS'] = '1'
    return env


def keyring_run(command, env):
    # The project's Linux script prepares the session bus and the keyring, then calls cargo; this cargo runs the built tests.
    folder = Path(os.environ['RUNNER_TEMP']) / 'gate-cargo'
    folder.mkdir(parents=True, exist_ok=True)
    (folder / 'command').write_text('\n'.join(command) + '\n', encoding='utf-8')
    cargo = folder / 'cargo'
    cargo.write_text(f'#!/usr/bin/env bash\nmapfile -t command < "{folder}/command"\ncd "{os.getcwd()}"\nexec "${{command[@]}}"\n', encoding='utf-8')
    cargo.chmod(0o755)
    env['PATH'] = f"{folder}{os.pathsep}{env['PATH']}"
    return ['dbus-run-session', '--', 'bash', 'scripts/linux-native-tests.sh', '--lib']


def chunks(names, limit=24000):
    # Windows bounds one command line to 32,767 characters.
    part, size = [], 0
    for name in names:
        if part and size + len(name) + 3 > limit:
            yield part
            part, size = [], 0
        part.append(name)
        size += len(name) + 3
    if part:
        yield part


def finish_stopped(executable, filters, text, run):
    # A test that never ends stops its process: run the tests behind it, and the failed ones again, because their messages are printed at the end.
    listing = subprocess.run([str(executable), *filters, '--list', '--format', 'terse'], capture_output=True, text=True, encoding='utf-8', errors='replace').stdout
    names = [line[:-6] for line in listing.splitlines() if line.endswith(': test')]
    stopped, results, runs = [], {}, 0
    while '[gate] stopped' in text and len(stopped) < 5:
        started = [match[1] for match in LIBTEST_STARTED.finditer(text)]
        ended = dict(LIBTEST_ENDED.findall(text))
        results.update((name, state) for name, state in ended.items() if name in names)
        hanging = next((name for name in reversed(started) if name in names), None)
        if hanging is None or hanging in ended:
            break
        stopped.append(hanging)
        text = ''
        for part in chunks([name for name in names if results.get(name, 'FAILED') == 'FAILED' and name not in stopped]):
            runs += 1
            text = run(part, runs)
            if '[gate] stopped' in text:
                break
            results.update((name, state) for name, state in LIBTEST_ENDED.findall(text) if name in names)
    return results, stopped


def command_shard(args):
    plan, executable = place_executable(args.binary)
    shard = plan['shards'][args.index - 1]
    label = f"{args.suite} shard {args.index}/{len(plan['shards'])}"
    log = logs_dir() / f'{args.job}-shard.log'
    env = test_environment()
    command = [str(executable), '--test-threads=1', *shard['filters']]
    cwd = None
    if args.keyring:
        command, cwd = keyring_run(command, env), '..'
    code, seconds, text = stream(command, log, cwd=cwd, env=env, direct=True, stall=TEST_STALL_SECONDS)
    stopped = []
    if '[gate] stopped' in text:
        begun = time.monotonic()

        def again(names, index):
            command, folder = [str(executable), '--test-threads=1', '--exact', *names], None
            environment = test_environment()
            if args.keyring:
                command, folder = keyring_run(command, environment), '..'
            return stream(command, logs_dir() / f'{args.job}-shard-{index}.log', cwd=folder, env=environment, direct=True, stall=TEST_STALL_SECONDS)[2]

        results, stopped = finish_stopped(executable, shard['filters'], text, again)
        seconds += round(time.monotonic() - begun)
    counts, failures, ok, children = classify('cargo', code, text, expect=shard['count'])
    if stopped:
        states = list(results.values())
        counts.update(passed=states.count('ok'), failed=states.count('FAILED'), ignored=states.count('ignored'), stopped=len(stopped))
        failures = [f'{name} (no output for {TEST_STALL_SECONDS} s)' for name in stopped] + [name for name, state in results.items() if state == 'FAILED'][:40]
    ok = ok and counts['suites'] == 1 and not stopped
    counts.update(listed=plan['listed'], listed_ignored=plan['ignored'], shards=len(plan['shards']), estimated_seconds=shard.get('seconds', 0))
    append(args.job, dict(job=args.job, label=label, kind='app-shard', suite=args.suite, exit=code, ok=ok, seconds=seconds, counts=counts, failures=failures, child_runs=children))
    return 0 if ok else 1


def command_filter(args):
    plan, executable = place_executable(args.binary)
    log = logs_dir() / f'{args.job}-filter.log'
    code, seconds, text = stream([str(executable), '--test-threads=1', *args.filters], log, env=test_environment(), direct=True, stall=TEST_STALL_SECONDS)
    counts, failures, ok, children = classify('cargo', code, text)
    ok = ok and counts['suites'] == 1
    counts.update(listed=plan['listed'])
    append(args.job, dict(job=args.job, label='app library filter ' + ' '.join(args.filters), kind='app-filter', exit=code, ok=ok, seconds=seconds, counts=counts, failures=failures, child_runs=children))
    return 0 if ok else 1


def command_comparators(args):
    plan, executable = place_executable(args.binary)
    status = 0
    for name in args.tests:
        log = logs_dir() / f'{args.job}-{slug(name.rsplit("::", 1)[-1])}.log'
        code, seconds, text = stream([str(executable), '--ignored', '--exact', name, '--test-threads=1'], log, env=test_environment(), direct=True, stall=TEST_STALL_SECONDS)
        counts, failures, ok, children = classify('cargo', code, text, expect=1)
        ok = ok and counts['passed'] == 1 and counts['ignored'] == 0
        append(args.job, dict(job=args.job, label=name.rsplit('::', 1)[-1], kind='comparator', exit=code, ok=ok, seconds=seconds, counts=counts, failures=failures, child_runs=children))
        status |= 0 if ok else 1
    return status


def command_crate_source(args):
    lock = tomllib.loads(Path(args.lock).read_text(encoding='utf-8'))
    found = [package for package in lock['package'] if package['name'] == args.crate and package.get('source', '').startswith('registry+')]
    assert len(found) == 1, f'Expected one registry package {args.crate}, found {len(found)}'
    name = f"{args.crate}-{found[0]['version']}"
    with urllib.request.urlopen(f'https://static.crates.io/crates/{args.crate}/{name}.crate', timeout=60) as response:
        data = response.read()
    assert hashlib.sha256(data).hexdigest() == found[0]['checksum'], f'{name} does not match the lock file'
    target = Path(os.environ.get('CARGO_HOME') or Path.home() / '.cargo') / 'registry/src/gate'
    target.mkdir(parents=True, exist_ok=True)
    with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as archive:
        archive.extractall(target, filter='data')
    print(f'unpacked {name}')


def command_summary(args):
    needs = json.loads(os.environ.get('NEEDS') or '{}')
    records = []
    for path in sorted(Path(args.dir).glob('*.jsonl')):
        records += [json.loads(line) for line in path.read_text(encoding='utf-8').splitlines() if line.strip()]
    lines = []
    for suite in ('app library', 'linux app library'):
        shards = [record for record in records if record['kind'] == 'app-shard' and record['suite'] == suite]
        if not shards:
            continue
        totals = {key: sum(record['counts'].get(key, 0) for record in shards) for key in ('passed', 'failed', 'ignored')}
        listed, listed_ignored, planned = shards[0]['counts']['listed'], shards[0]['counts']['listed_ignored'], shards[0]['counts']['shards']
        complete = len(shards) == planned and totals['passed'] + totals['failed'] + totals['ignored'] == listed
        ok = all(record['ok'] for record in shards) and complete and totals['ignored'] == listed_ignored
        children = [child for record in shards for child in record.get('child_runs', [])]
        lines.append(f"{suite}: {'pass' if ok else 'FAIL'} - {totals['passed']} passed, {totals['failed']} failed, {totals['ignored']} ignored, listed {listed} ({listed_ignored} ignored), {len(shards)} of {planned} shards, longest {max(record['seconds'] for record in shards)} s, shortest {min(record['seconds'] for record in shards)} s")
        for record in sorted(shards, key=lambda record: record['label']):
            lines.append(f"  {record['label']}: {'pass' if record['ok'] else 'FAIL'} {record['counts']['passed']} passed, {record['counts']['failed']} failed, {record['counts']['ignored']} ignored of {record['counts']['expected']} ({record['seconds']} s, estimated {record['counts'].get('estimated_seconds', '?')} s)")
        if children:
            names = sorted({child['name'] or '?' for child in children})
            failed = [child['name'] or '?' for child in children if not child['ok']]
            lines.append(f"  child runs: {len(children)} runs of {len(names)} tests that re-run part of themselves in a child copy of the test executable (crash, restart and process-boundary checks); each test is counted once, by its parent result above{'; child failures: ' + ', '.join(failed) if failed else ''}")
            lines.append(f"    {', '.join(names)}")
    known = {tuple(part.strip() for part in entry.split(':', 1)) for entry in (os.environ.get('GATE_KNOWN_FAILURES') or '').splitlines() if ':' in entry}
    seen, unexplained = set(), []
    for job, result in needs.items():
        state = result.get('result')
        own = [record for record in records if record['job'] == job or record['job'].startswith(job + '-')]
        detail = '; '.join(f"{record['label']}: {'pass' if record['ok'] else 'FAIL'} " + ', '.join(f'{key} {value}' for key, value in record['counts'].items()) + f" ({record['seconds']} s)" for record in own if record['kind'] != 'app-shard')
        lines.append(f"{job}: {state}{' - ' + detail if detail else ''}")
        parts = [record for record in own if record['kind'] == 'vitest' and record['job'] != job]
        if len(parts) > 1:
            lines.append('  total: ' + ', '.join(f"{key} {sum(record['counts'].get(key, 0) for record in parts)}" for key in ('passed', 'failed', 'skipped', 'files')) + f", {len(parts)} shards")
        for record in own:
            for failure in record['failures']:
                if (job, failure) in known:
                    seen.add((job, failure))
                    lines.append(f"  {record['label']} known failure: {failure}")
                else:
                    unexplained.append(failure)
                    lines.append(f"  {record['label']} failed: {failure}")
            if not record['ok'] and not record['failures']:
                unexplained.append(record['label'])
        if state not in ('success', 'skipped') and not any(not record['ok'] for record in own):
            unexplained.append(f'{job} {state}')
    for job, failure in sorted(known - seen):
        if needs.get(job, {}).get('result') in (None, 'skipped', 'cancelled'):
            continue
        lines.append(f"known failure not seen: {job}:{failure}")
    states = [result.get('result') for result in needs.values()]
    verdict = 'green' if all(state in ('success', 'skipped') for state in states) else 'known-failures-only' if seen and not unexplained else 'red'
    lines.append(f"verdict: {verdict}{' (' + str(len(seen)) + ' known failures)' if seen else ''}")
    text = '\n'.join(lines) + '\n'
    print(text)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / 'gate-summary.txt').write_text(text, encoding='utf-8')
    (out / 'gate-records.json').write_text(json.dumps(dict(needs=needs, records=records), indent=1) + '\n', encoding='utf-8')
    summary = os.environ.get('GITHUB_STEP_SUMMARY')
    if summary:
        with open(summary, 'a', encoding='utf-8') as file:
            file.write('```\n' + text + '```\n')
    return 0


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest='name', required=True)
    verify = commands.add_parser('verify')
    verify.add_argument('--source', default='source')
    verify.add_argument('--control', default='control')
    run = commands.add_parser('exec')
    run.add_argument('--job', required=True)
    run.add_argument('--label', required=True)
    run.add_argument('--kind', required=True, choices=['cargo', 'check', 'svelte', 'vitest', 'node', 'probes', 'boundary', 'plain'])
    run.add_argument('--report')
    run.add_argument('--expect', type=int)
    run.add_argument('--env', action='append', default=[])
    run.add_argument('--direct', action='store_true')
    run.add_argument('command', nargs=argparse.REMAINDER)
    build = commands.add_parser('build')
    build.add_argument('--job', required=True)
    build.add_argument('--out', required=True)
    build.add_argument('--shards', type=int, required=True)
    build.add_argument('--times', default='rust-gate-times.json')
    build.add_argument('command', nargs=argparse.REMAINDER)
    shard = commands.add_parser('shard')
    shard.add_argument('--job', required=True)
    shard.add_argument('--binary', required=True)
    shard.add_argument('--index', type=int, required=True)
    shard.add_argument('--suite', default='app library')
    shard.add_argument('--keyring', action='store_true')
    filtered = commands.add_parser('filter')
    filtered.add_argument('--job', required=True)
    filtered.add_argument('--binary', required=True)
    filtered.add_argument('filters', nargs='+')
    comparators = commands.add_parser('comparators')
    comparators.add_argument('--job', required=True)
    comparators.add_argument('--binary', required=True)
    comparators.add_argument('tests', nargs='+')
    source = commands.add_parser('crate-source')
    source.add_argument('--lock', required=True)
    source.add_argument('crate')
    summary = commands.add_parser('summary')
    summary.add_argument('--dir', required=True)
    summary.add_argument('--out', required=True)
    args = parser.parse_args()
    handler = dict(verify=command_verify, exec=command_exec, build=command_build, shard=command_shard, filter=command_filter, comparators=command_comparators, summary=command_summary, **{'crate-source': command_crate_source})[args.name]
    sys.exit(handler(args) or 0)


if __name__ == '__main__':
    main()
