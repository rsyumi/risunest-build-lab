"""Experimental addition to the generated benchmark Xcode project: the product's Live Activity extension."""
import pathlib
import re

EXTENSION = "RisuNestLiveActivity"


def add_live_activity(project: pathlib.Path, root: pathlib.Path, bench_id: str) -> None:
    """Adds the product's widget extension sources as a target of the generated XcodeGen spec and embeds it."""
    text = project.read_text()
    if EXTENSION + ":" in text:
        return
    app = re.search(r"^  (\S+_iOS):\n", text, re.M)
    assert app, "Generated app target not found"
    dependencies = text.find("\n    dependencies:\n", app.end())
    assert dependencies != -1, "Generated app dependencies not found"
    insert_at = dependencies + len("\n    dependencies:\n")
    text = text[:insert_at] + "      - target: " + EXTENSION + "\n" + text[insert_at:]
    version = re.search(r"CFBundleShortVersionString: ['\"]?([0-9.]+)", text)
    version = version.group(1) if version else "0.1.0"
    product = root / "src-tauri/gen/apple" / EXTENSION
    target = f"""  {EXTENSION}:
    type: app-extension
    platform: iOS
    deploymentTarget: "16.4"
    sources:
      - path: {product / (EXTENSION + ".swift")}
      - path: {product / "Assets.xcassets"}
      - path: {root / "crates/tauri-plugin-ios-native/ios/Sources/RisuNestActivityAttributes.swift"}
    info:
      path: {EXTENSION}/Info.plist
      properties:
        CFBundleDisplayName: RisuNest
        CFBundleShortVersionString: "{version}"
        CFBundleVersion: "{version}"
        NSExtension:
          NSExtensionPointIdentifier: com.apple.widgetkit-extension
    settings:
      base:
        PRODUCT_BUNDLE_IDENTIFIER: {bench_id}.liveactivity
        PRODUCT_NAME: {EXTENSION}
        SWIFT_VERSION: "5.0"
        TARGETED_DEVICE_FAMILY: "1,2"
        ARCHS: [arm64]
        APPLICATION_EXTENSION_API_ONLY: YES
        SKIP_INSTALL: YES
        LD_RUNPATH_SEARCH_PATHS: "$(inherited) @executable_path/Frameworks @executable_path/../../Frameworks"
"""
    marker = "\ntargets:\n"
    assert text.count(marker) == 1, "Generated targets section not found"
    text = text.replace(marker, marker + target)
    project.write_text(text)


def check_embedded(app: pathlib.Path) -> None:
    extension = app / "PlugIns" / (EXTENSION + ".appex")
    assert (extension / "Info.plist").is_file(), "Live Activity extension not embedded"
