"""Prepares agent builds and the test runner for a real iPhone, or for a simulator. Runs on macOS and contacts nothing.

python3 package.py <iphoneos|iphonesimulator> <driver.js> <plan.json> <output> <name>=<RisuNest.app> ...
Each build gets an identifier of its own, io.github.rsyumi.risunest.<name>, so that one phone holds several, and loads the library of bridge.m.
"""
import json
import pathlib
import plistlib
import shutil
import struct
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
IDENTIFIER = "io.github.rsyumi.risunest"
LIBRARY = "AppRunBridge.dylib"


def run(*args, cwd=None):
    print("+", " ".join(map(str, args)), flush=True)
    subprocess.run(list(map(str, args)), cwd=cwd, check=True)


def load_library(binary, name):
    """Adds a load command behind the others, where a linker leaves room."""
    body = bytearray(binary.read_bytes())
    magic, _, _, _, count, size = struct.unpack_from("<6I", body)
    assert magic == 0xFEEDFACF, "a binary for one 64-bit processor"
    at, first = 32, len(body)
    for _ in range(count):
        command, length = struct.unpack_from("<2I", body, at)
        if command == 0x19:
            for section in range(struct.unpack_from("<I", body, at + 64)[0]):
                first = min(first, struct.unpack_from("<I", body, at + 72 + 80 * section + 48)[0] or first)
        at += length
    path = name.encode() + b"\0"
    length = (24 + len(path) + 7) // 8 * 8
    # Signing adds a command of its own.
    assert first >= at + length + 16 and not any(body[at:at + length]), f"{first - at} bytes of room for {length}"
    body[at:at + length] = struct.pack("<6I", 0xC, length, 24, 2, 0x10000, 0x10000) + path.ljust(length - 24, b"\0")
    struct.pack_into("<2I", body, 16, count + 1, size + length)
    binary.write_bytes(body)


def change(path, **values):
    info = plistlib.loads(path.read_bytes())
    info.update(values)
    path.write_bytes(plistlib.dumps(info))
    return info


def sign(path):
    for inner in [*sorted((path / "Frameworks").glob("*")), *sorted((path / "PlugIns").glob("*"))]:
        run("codesign", "--force", "--sign", "-", inner)
    run("codesign", "--force", "--sign", "-", path)
    run("codesign", "--verify", "--deep", "--strict", path)


def prepare(app, name, library, output):
    target = output / name / app.name
    shutil.copytree(app, target, symlinks=True)
    identifier = f"{IDENTIFIER}.{name}"
    info = change(target / "Info.plist", CFBundleIdentifier=identifier, BGTaskSchedulerPermittedIdentifiers=[identifier + ".generation"])
    for extension in (target / "PlugIns").glob("*.appex"):
        change(extension / "Info.plist", CFBundleIdentifier=identifier + ".liveactivity")
    (target / "Frameworks").mkdir(exist_ok=True)
    shutil.copy(library, target / "Frameworks" / LIBRARY)
    load_library(target / info["CFBundleExecutable"], f"@executable_path/Frameworks/{LIBRARY}")
    sign(target)
    payload = output / name / "Payload"
    target.parent.joinpath(app.name).rename(payload.parent / "moved")
    payload.mkdir()
    (payload.parent / "moved").rename(payload / app.name)
    run("zip", "-q", "-r", "-y", output / f"{name}.ipa", "Payload", cwd=output / name)


def main():
    sdk, driver, plan, output, *builds = sys.argv[1:]
    output = pathlib.Path(output).resolve()
    output.mkdir(parents=True)
    library = output / LIBRARY
    target = "arm64-apple-ios16.4" + ("" if sdk == "iphoneos" else "-simulator")
    run("xcrun", "--sdk", sdk, "clang", "-target", target, "-dynamiclib", "-fobjc-arc", "-Wall", "-framework", "UIKit", "-framework", "WebKit",
        "-install_name", f"@executable_path/Frameworks/{LIBRARY}", HERE.parent / "bridge.m", "-o", library)
    for build in builds:
        name, _, app = build.partition("=")
        prepare(pathlib.Path(app), name, library, output)

    project = output / "project"
    project.mkdir()
    shutil.copy(driver, project / "driver.js")
    shutil.copy(plan, project / "plan.json")
    (project / "project.json").write_text(json.dumps({"name": "DeviceTests", "targets": {"DeviceTests": {
        "type": "bundle.ui-testing", "platform": "iOS", "deploymentTarget": "16.4",
        "sources": [str(HERE / "DeviceTests.m"), {"path": "driver.js", "buildPhase": "resources"}, {"path": "plan.json", "buildPhase": "resources"}],
        "dependencies": [{"sdk": "JavaScriptCore.framework"}],
        "settings": {"base": {"GENERATE_INFOPLIST_FILE": "YES", "PRODUCT_BUNDLE_IDENTIFIER": IDENTIFIER + ".devicetests", "CLANG_ENABLE_OBJC_ARC": "YES"}},
    }}, "schemes": {"DeviceTests": {"build": {"targets": {"DeviceTests": ["test"]}}, "test": {"targets": ["DeviceTests"]}}}}))
    run("xcodegen", "generate", "--spec", "project.json", cwd=project)
    run("xcodebuild", "-quiet", "build-for-testing", "-project", "DeviceTests.xcodeproj", "-scheme", "DeviceTests", "-sdk", sdk,
        "-destination", "generic/platform=iOS" + ("" if sdk == "iphoneos" else " Simulator"), "-derivedDataPath", "DerivedData",
        "CODE_SIGNING_ALLOWED=NO", "ARCHS=arm64", cwd=project)
    products = project / "DerivedData/Build/Products"
    runner = products / f"Debug-{sdk}" / "DeviceTests-Runner.app"
    for inner in (runner / "PlugIns").glob("*.xctest"):
        run("codesign", "--force", "--sign", "-", inner)
    run("codesign", "--force", "--deep", "--sign", "-", runner)
    config, = products.glob("*.xctestrun")
    run("plutil", "-p", config)
    run("zip", "-q", "-r", "-y", output / "DeviceTests.zip", f"Debug-{sdk}", config.name, cwd=products)


if __name__ == "__main__":
    main()
