import json, os, pathlib, plistlib, re, subprocess, sys, time, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

root = pathlib.Path.cwd()
artifacts = root / 'artifacts'
bench = root / 'benchmarks/ios/native'
product_binary=pathlib.Path((artifacts/'executable-path.txt').read_text()).read_bytes()
assert all(marker not in product_binary for marker in [b'ios_bench_phase',b'ios_bench_report',b'RISUNEST_IOS_PHASE']), 'Verification commands in product binary'
del product_binary

def run(args, cwd=root, env=None):
    print('+', ' '.join(map(str,args)), flush=True)
    try:
        return subprocess.check_output(args, cwd=cwd, env=env, text=True, stderr=subprocess.STDOUT)
    except subprocess.CalledProcessError as error:
        print(error.output, flush=True)
        raise

def run_app_lock_frames():
    runner=root/'benchmarks/appLock/frames.py'
    arguments=[sys.executable,str(runner),'--device',device,'--artifacts',str(artifacts/'app-lock-frames')]
    if '--capture-input' in run([sys.executable,str(runner),'--help']):
        arguments.extend(['--capture-input',os.environ['IOS_APP_LOCK_CAPTURE_INPUT']])
    print(run(arguments))

env = os.environ.copy()
env['TAURI_ENV_PLATFORM'] = 'ios'
print(run(['pnpm','exec','vite','build','--mode','agent','--config','benchmarks/ios/vite.config.ts'],env=env))
print(run(['node',str(root/'node_modules/@tauri-apps/cli/tauri.js'),'ios','init','--ci','--skip-targets-install'],cwd=bench))
apple = bench / 'gen/apple'
project = apple / 'project.yml'
text = project.read_text()
assert 'node tauri ios xcode-script' in text, 'Unexpected generated Xcode command'
project.write_text(text.replace('node tauri ios xcode-script', 'node ' + str(root/'node_modules/@tauri-apps/cli/tauri.js') + ' ios xcode-script'))
print(run(['xcodegen','generate','--spec','project.yml'],cwd=apple))
for path in apple.glob('*_iOS/Info.plist'):
    info=plistlib.loads(path.read_bytes())
    info['BGTaskSchedulerPermittedIdentifiers']=['io.github.rsyumi.risunest.ios.bench.generation']
    info['UIBackgroundModes']=['processing']
    info['NSLocalNetworkUsageDescription']='Connect to the synthetic local verification server.'
    product_info=plistlib.loads((root/'src-tauri/gen/apple/risunest_iOS/Info.plist').read_bytes())
    if 'NSFaceIDUsageDescription' in product_info:
        info['NSFaceIDUsageDescription']=product_info['NSFaceIDUsageDescription']
    info['UIFileSharingEnabled']=True
    info['LSSupportsOpeningDocumentsInPlace']=True
    path.write_bytes(plistlib.dumps(info))

for path in apple.glob('Sources/**/*'):
    if path.is_file() and path.suffix in ['.mm','.h']:
        path.write_text(path.read_text().replace('start_app', 'ios_bench_start'))
print(run(['node',str(root/'node_modules/@tauri-apps/cli/tauri.js'),'ios','build','--ci','--target','aarch64-sim','--no-sign'],cwd=bench))
identifier = 'io.github.rsyumi.risunest.ios.bench'
apps = []
for app in apple.rglob('*.app'):
    info = app / 'Info.plist'
    if info.exists():
        data=plistlib.loads(info.read_bytes())
        if data.get('CFBundleIdentifier') == identifier and data.get('CFBundleSupportedPlatforms') == ['iPhoneSimulator']:
            apps.append(app)
assert len(apps)==1, apps
app=apps[0]
print(run(['codesign','--force','--deep','--sign','-',str(app)]))
runtimes=json.loads(run(['xcrun','simctl','list','runtimes','--json']))['runtimes']
wanted_runtime=os.environ.get('IOS_CHECK_RUNTIME','')
runtimes=[x for x in runtimes if x['isAvailable'] and '.iOS-' in x['identifier'] and (not wanted_runtime or x['version']==wanted_runtime or x['version'].startswith(wanted_runtime+'.'))]
assert runtimes, 'No available iOS runtime '+wanted_runtime
runtime=sorted(runtimes,key=lambda x:(tuple(map(int,x['version'].split('.'))),len(x.get('supportedDeviceTypes',[]))))[-1]
types=json.loads(run(['xcrun','simctl','list','devicetypes','--json']))['devicetypes']
available=json.loads(run(['xcrun','simctl','list','devices','available','--json']))['devices'].get(runtime['identifier'],[])
def retried_tests(log):
    outcomes={}
    for name,outcome in re.findall(r"Test Case '-\[\S+ (\w+)\]' (passed|failed)",log):
        outcomes.setdefault(name,set()).add(outcome)
    return sorted(name for name,seen in outcomes.items() if seen=={'passed','failed'})

def ui_tests(*selection):
    uitests=root/'.ios-ui-tests'
    uitests.mkdir()
    spec={
        'name':'RisuNestUITests',
        'targets':{'RisuNestUITests':{
            'type':'bundle.ui-testing','platform':'iOS','deploymentTarget':'16.4',
            'sources':[str(root/'benchmarks/ios/NativeUITests.swift')],
            'settings':{'base':{'GENERATE_INFOPLIST_FILE':'YES','PRODUCT_BUNDLE_IDENTIFIER':identifier+'.uitests'}}}},
        'schemes':{'RisuNestUITests':{'build':{'targets':{'RisuNestUITests':['test']}},'test':{'targets':['RisuNestUITests']}}}
    }
    (uitests/'project.json').write_text(json.dumps(spec))
    print(run(['xcodegen','generate','--spec','project.json'],cwd=uitests))
    ui_log=run(['xcodebuild','test','-project','RisuNestUITests.xcodeproj','-scheme','RisuNestUITests',
               '-destination','platform=iOS Simulator,id='+device,'-derivedDataPath',str(uitests/'DerivedData'),
               '-resultBundlePath',str(artifacts/'ios-ui.xcresult'),
               '-retry-tests-on-failure','-test-iterations','2',*selection,
               'CODE_SIGNING_ALLOWED=NO'],cwd=uitests)
    print(ui_log)
    retried=retried_tests(ui_log)
    (artifacts/'ios-ui-retried.txt').write_text(''.join(name+'\n' for name in retried))
    for name in retried:
        print('::warning title=iOS UI test retried::'+name+' failed and then passed on retry',flush=True)

def compatible_type(prefix):
    names={item['name'] for item in available if item['isAvailable'] and item['name'].startswith(prefix)}
    if not names:
        names={item['name'] for item in runtime.get('supportedDeviceTypes',[]) if item['name'].startswith(prefix)}
    candidates=[item for item in types if item['name'] in names]
    assert candidates, 'No compatible '+prefix+' device for '+runtime['identifier']
    return candidates[0]
phone=compatible_type('iPhone')
device=run(['xcrun','simctl','create','RisuNest synthetic iOS',phone['identifier'],runtime['identifier']]).strip()
(artifacts/'ios-device.json').write_text(json.dumps({'udid':device,'runtime':runtime['version'],'device':phone['name']}))

current_pid=None
device_prefix=''
memory={}
def collect(phase,timeout=600):
    container=pathlib.Path(run(['xcrun','simctl','get_app_container',device,identifier,'data']).strip())
    deadline=time.monotonic()+timeout
    while time.monotonic()<deadline:
        if current_pid is not None:
            rss=subprocess.run(['ps','-p',str(current_pid),'-o','rss='],capture_output=True,text=True)
            if rss.returncode != 0:
                raise RuntimeError('Owned simulator process exited during '+phase)
            if rss.returncode == 0 and rss.stdout.strip().isdigit():
                memory.setdefault(device_prefix+phase,[]).append(int(rss.stdout.strip()))
                (artifacts/'ios-native-rss-kib.json').write_text(json.dumps(memory))
        matches=list(container.rglob('verification-'+phase+'.jsonl'))
        if matches:
            text=matches[0].read_text()
            complete_text=text[:text.rfind('\n')+1]
            records=[json.loads(line) for line in complete_text.splitlines() if line]
            (artifacts/('ios-'+device_prefix+phase+'.jsonl')).write_text(text)
            if any(x['stage']=='failure' for x in records): raise RuntimeError(records[-1])
            if any(x['stage']=='complete' for x in records): return records
        time.sleep(2)
    raise RuntimeError('Timed out: '+phase)

class StreamHandler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if self.path not in ['/stream','/slow']:
            self.send_error(404); return
        payload=('data: {"text":"합성🐿️"}\n\n' * (8 if self.path=='/stream' else 200)).encode()
        self.send_response(200)
        self.send_header('Content-Type','text/event-stream')
        self.send_header('Content-Length',str(len(payload)))
        self.end_headers()
        try:
            for offset in range(0,len(payload),7):
                self.wfile.write(payload[offset:offset+7]); self.wfile.flush(); time.sleep(.01)
        except (BrokenPipeError, ConnectionResetError): pass
server=ThreadingHTTPServer(('127.0.0.1',0),StreamHandler)
threading.Thread(target=server.serve_forever,daemon=True).start()

def launch(phase):
    global current_pid
    child=os.environ.copy();child['SIMCTL_CHILD_RISUNEST_IOS_PHASE']=phase
    child['SIMCTL_CHILD_RISUNEST_IOS_STREAM_URL']='http://127.0.0.1:'+str(server.server_port)
    output=run(['xcrun','simctl','launch','--terminate-running-process',
                '--stdout='+str(artifacts/('ios-'+device_prefix+phase+'.stdout.log')),
                '--stderr='+str(artifacts/('ios-'+device_prefix+phase+'.stderr.log')),device,identifier],env=child)
    print(output)
    current_pid=int(output.strip().rsplit(':',1)[1])

launch_diagnostics=os.environ.get('IOS_CHECK_LAUNCH_DIAGNOSTICS')=='true'
product_launched=False
def product_first_launch():
    global product_launched
    product_launched=True
    product=pathlib.Path((artifacts/'app-path.txt').read_text())
    print(run(['codesign','--force','--deep','--sign','-',str(product)]))
    print(run(['xcrun','simctl','install',device,str(product)]))
    if not launch_diagnostics:
        print(run(['xcrun','simctl','launch',device,'io.github.rsyumi.risunest']))
        time.sleep(15)
        print(run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-product-first-launch.png')]))
        return product
    output=run(['xcrun','simctl','launch',
                '--stdout='+str(artifacts/'ios-product-first-launch.stdout.log'),
                '--stderr='+str(artifacts/'ios-product-first-launch.stderr.log'),device,'io.github.rsyumi.risunest'])
    print(output)
    pid=int(output.strip().rsplit(':',1)[1])
    alive={}
    for wait,seconds,name in [(15,15,'ios-product-first-launch.png'),(45,60,'ios-product-first-launch-60s.png')]:
        time.sleep(wait)
        alive[seconds]=subprocess.run(['ps','-p',str(pid)],capture_output=True).returncode==0
        subprocess.run(['xcrun','simctl','io',device,'screenshot',str(artifacts/name)],check=False)
    with (artifacts/'ios-product-first-launch.log').open('w') as log:
        subprocess.run(['xcrun','simctl','spawn',device,'log','show','--last','2m','--style','compact',
                        '--predicate','processIdentifier == '+str(pid)],stdout=log,stderr=subprocess.STDOUT,check=False)
    (artifacts/'ios-product-first-launch.json').write_text(json.dumps({'pid':pid,'aliveAfterSeconds':alive}))
    return product

try:
    print(run(['xcrun','simctl','boot',device]))
    print(run(['xcrun','simctl','bootstatus',device,'-b']))
    print(run(['xcrun','simctl','install',device,str(app)]))
    if os.environ.get('IOS_CHECK_SCOPE', 'full') == 'app-lock':
        frame_runner=root/'benchmarks/appLock/frames.py'
        if not frame_runner.is_file():
            raise RuntimeError('The selected source has no app-lock frame runner')
        run_app_lock_frames()
        (artifacts/'ios-runtime-result.json').write_text(json.dumps({'passed':True,'scope':'app-lock','appLockFrames':True}))
        sys.exit(0)
    if os.environ.get('IOS_CHECK_SCOPE', 'full') == 'app-lock-ui':
        ui_tests('-only-testing:RisuNestUITests/NativeUITests/testAppLockInactiveDepartures')
        (artifacts/'ios-runtime-result.json').write_text(json.dumps({'passed':True,'scope':'app-lock-ui'}))
        sys.exit(0)
    launch('contracts');first=collect('contracts')
    launch('reload');second=collect('reload',120)
    before=next(x['result'] for x in first if x['stage']=='persistence')
    after=next(x['result'] for x in second if x['stage']=='reload')
    assert before['finalHash']==after['finalHash'] and before['revision']==after['revision'], 'restart changed stored data'
    launch('restore');collect('restore',120)
    launch('background');time.sleep(3)
    print(run(['xcrun','simctl','launch',device,'com.apple.Preferences']))
    time.sleep(10)
    print(run(['xcrun','simctl','launch',device,identifier]))
    collect('background',120)
    print(run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-harness.png')]))
    launch('app');collect('app',180)
    print(run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-product-chat.png')]))
    launch('app-restart');collect('app-restart',120)
    ui_tests('-skip-testing:RisuNestUITests/NativeUITests/testLegacyRestore100Raw',
             '-skip-testing:RisuNestUITests/NativeUITests/testLegacyRestore100Gzip',
             '-skip-testing:RisuNestUITests/NativeUITests/testLegacyRestore300Raw',
             '-skip-testing:RisuNestUITests/NativeUITests/testLegacyRestore300Gzip',
             '-skip-testing:RisuNestUITests/NativeUITests/testLegacyRestore600Raw',
             '-skip-testing:RisuNestUITests/NativeUITests/testLegacyRestore600Gzip',
             # Needs a staged v1 library, which this check does not provide.
             '-skip-testing:RisuNestUITests/NativeUITests/testSchemaUpgradeAndRestart',
             '-skip-testing:RisuNestUITests/NativeUITests/testDeviceCore')
    frame_runner=root/'benchmarks/appLock/frames.py'
    if frame_runner.is_file():
        run_app_lock_frames()
    product=product_first_launch()
    print(run(['xcrun','simctl','shutdown',device]))
    tablet_checked=os.environ.get('IOS_CHECK_IPAD')=='true'
    if tablet_checked:
        tablet=compatible_type('iPad')
        device_prefix='ipad-'
        device=run(['xcrun','simctl','create','RisuNest synthetic iPad',tablet['identifier'],runtime['identifier']]).strip()
        print(run(['xcrun','simctl','boot',device]))
        print(run(['xcrun','simctl','bootstatus',device,'-b']))
        print(run(['xcrun','simctl','install',device,str(app)]))
        launch('ipad');collect('ipad',120)
        print(run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-ipad.png')]))
        launch('app');collect('app',180)
        print(run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-product-chat-ipad.png')]))
        launch('app-restart');collect('app-restart',120)
        print(run(['xcrun','simctl','install',device,str(product)]))
        print(run(['xcrun','simctl','launch',device,'io.github.rsyumi.risunest']))
        time.sleep(15)
        print(run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-product-ipad.png')]))
    (artifacts/'ios-runtime-result.json').write_text(json.dumps({'passed':True,'restartExact':True,'productUIPhoneAndPad':tablet_checked}))
except Exception:
    subprocess.run(['xcrun','simctl','io',device,'screenshot',str(artifacts/'ios-failure.png')],check=False)
    if current_pid:
        with (artifacts/'ios-owned-process.log').open('w') as output:
            subprocess.run(['xcrun','simctl','spawn',device,'log','show','--last','3m','--style','compact',
                            '--predicate','processIdentifier == '+str(current_pid)],stdout=output,stderr=subprocess.STDOUT,check=False)
    if launch_diagnostics and not product_launched:
        try:
            product_first_launch()
        except Exception as error:
            print('Product launch diagnostics failed:',error,flush=True)
    raise
finally:
    if (artifacts/'ios-ui.xcresult').exists():
        subprocess.run(['xcrun','xcresulttool','export','attachments','--path',str(artifacts/'ios-ui.xcresult'),
                        '--output-path',str(artifacts/'ios-ui-attachments')],check=False)
    subprocess.run(['xcrun','simctl','shutdown',device],check=False)
