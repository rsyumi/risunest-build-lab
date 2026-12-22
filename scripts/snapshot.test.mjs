import { test } from "node:test";
import assert from "node:assert/strict";
import {
  mkdtempSync,
  mkdirSync,
  writeFileSync,
  readFileSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { exportSnapshot, verifySnapshot, git, exclusion, sha256 } from "./snapshot.mjs";

function fixture(t) {
  const root = mkdtempSync(path.join(tmpdir(), "build-lab-synthetic-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const repo = path.join(root, "repo");
  mkdirSync(repo);
  git(repo, ["init", "-q"]);
  git(repo, ["config", "user.name", "Synthetic Test"]);
  git(repo, ["config", "user.email", "test@example.invalid"]);
  git(repo, ["config", "core.autocrlf", "false"]);
  function put(name, value) {
    const file = path.join(repo, name);
    mkdirSync(path.dirname(file), { recursive: true });
    writeFileSync(file, value);
  }
  put("package.json", '{"synthetic":true}\n');
  put("src/main.ts", "export const synthetic = true;\n");
  put("LICENSE", "Synthetic license fixture\n");
  put("public/token/example/SOURCE.md", "Synthetic attribution\n");
  put("README.md", "Synthetic excluded explanation\n");
  put("server/sync/README.md", "Synthetic packaged usage\n");
  put("server/manager/README.md", "Synthetic excluded explanation\n");
  put(".github/workflows/release.yml", "synthetic\n");
  put(".env", "SYNTHETIC_ONLY=true\n");
  put(".env.agent", "VITE_SYNTHETIC=true\n");
  put("docs/private.md", "Synthetic private placeholder\n");
  put("src-tauri/key.txt", "synthetic placeholder\n");
  git(repo, ["add", "--all"]);
  git(repo, ["commit", "-qm", "test: synthetic inputs"]);
  const commit = git(repo, ["rev-parse", "HEAD"]).toString().trim();
  return { root, repo, put, commit, destination: path.join(root, "snapshot") };
}
test("exports only the selected commit, reproducibly, with licenses and every lane", (t) => {
  const f = fixture(t);
  f.put("src/main.ts", "uncommitted synthetic change");
  f.put("src/untracked.ts", "synthetic");
  const first = exportSnapshot(f.repo, f.commit, "macos", f.destination);
  assert.equal(
    readFileSync(path.join(f.destination, "src/main.ts"), "utf8"),
    "export const synthetic = true;\n",
  );
  const second = exportSnapshot(
    f.repo,
    f.commit,
    "ios",
    path.join(f.root, "ios"),
  );
  const third = exportSnapshot(
    f.repo,
    f.commit,
    "linux",
    path.join(f.root, "linux"),
  );
  const fourth = exportSnapshot(
    f.repo,
    f.commit,
    "sync",
    path.join(f.root, "sync"),
  );
  assert.equal(first.file_list_sha256, second.file_list_sha256);
  assert.equal(first.file_list_sha256, third.file_list_sha256);
  assert.equal(first.file_list_sha256, fourth.file_list_sha256);
  assert.equal(first.source_tree, second.source_tree);
  assert.equal(first.source_tree, third.source_tree);
  assert.equal(first.source_tree, fourth.source_tree);
  const manifest = JSON.parse(
    readFileSync(path.join(f.destination, ".build-lab/files.json")),
  );
  assert.deepEqual(
    manifest.included.map((f) => f.path),
    [
      ".env.agent",
      "LICENSE",
      "package.json",
      "public/token/example/SOURCE.md",
      "server/sync/README.md",
      "src/main.ts",
    ],
  );
  assert.equal(manifest.excluded.length, 6);
  assert.deepEqual(
    exportSnapshot(f.repo, f.commit, "macos", path.join(f.root, "again")),
    first,
  );
});
test("exports the runtime SVG logo while preserving older snapshot rules", (t) => {
  const f = fixture(t);
  const logoPath = "src-tauri/icon-src/logo.svg";
  f.put(logoPath, '<svg xmlns="http://www.w3.org/2000/svg"/>');
  f.put("src-tauri/icon-src/fg.svg", '<svg xmlns="http://www.w3.org/2000/svg"/>');
  git(f.repo, ["add", "--all"]);
  git(f.repo, ["commit", "-qm", "test: runtime logo input"]);
  const commit = git(f.repo, ["rev-parse", "HEAD"]).toString().trim();
  exportSnapshot(f.repo, commit, "macos", f.destination);
  assert.equal(readFileSync(path.join(f.destination, logoPath), "utf8"), '<svg xmlns="http://www.w3.org/2000/svg"/>');
  verifySnapshot(f.destination, "macos");
  const filesPath = path.join(f.destination, ".build-lab/files.json");
  const sourcePath = path.join(f.destination, ".build-lab/source.json");
  const manifest = JSON.parse(readFileSync(filesPath));
  const logo = manifest.included.find(record => record.path === logoPath);
  manifest.included = manifest.included.filter(record => record !== logo);
  manifest.excluded.push({ ...logo, reason: "unused-source" });
  manifest.excluded.sort((a, b) => a.path < b.path ? -1 : a.path > b.path ? 1 : 0);
  const bytes = Buffer.from(JSON.stringify(manifest));
  writeFileSync(filesPath, bytes);
  rmSync(path.join(f.destination, logoPath));
  const metadata = JSON.parse(readFileSync(sourcePath));
  metadata.exclusion_rules_version = "risunest-build-inputs-v2";
  metadata.file_list_sha256 = sha256(bytes);
  writeFileSync(sourcePath, JSON.stringify(metadata));
  verifySnapshot(f.destination, "macos");
  assert.equal(exclusion(logoPath, "risunest-build-inputs-v1"), "unused-source");
  assert.equal(exclusion(logoPath), null);
  assert.equal(exclusion("src-tauri/icon-src/fg.svg"), "unused-source");
});
test("rejects wrong lane and abbreviated source revision", (t) => {
  const f = fixture(t);
  exportSnapshot(f.repo, f.commit, "macos", f.destination);
  assert.throws(() => verifySnapshot(f.destination, "ios"), /lane mismatch/);
  assert.throws(
    () => exportSnapshot(f.repo, "HEAD", "macos", path.join(f.root, "other")),
    /full SHA/,
  );
});

test("old snapshots keep their original document exclusion rules", (t) => {
  const f = fixture(t);
  exportSnapshot(f.repo, f.commit, "sync", f.destination);
  const filesPath = path.join(f.destination, ".build-lab/files.json");
  const sourcePath = path.join(f.destination, ".build-lab/source.json");
  const manifest = JSON.parse(readFileSync(filesPath));
  const readme = manifest.included.find(record => record.path === "server/sync/README.md");
  manifest.included = manifest.included.filter(record => record !== readme);
  manifest.excluded.push({ ...readme, reason: "explanatory-document" });
  manifest.excluded.sort((a, b) => a.path < b.path ? -1 : a.path > b.path ? 1 : 0);
  const bytes = Buffer.from(JSON.stringify(manifest));
  writeFileSync(filesPath, bytes);
  rmSync(path.join(f.destination, readme.path));
  const metadata = JSON.parse(readFileSync(sourcePath));
  metadata.exclusion_rules_version = "risunest-build-inputs-v1";
  metadata.file_list_sha256 = sha256(bytes);
  writeFileSync(sourcePath, JSON.stringify(metadata));
  verifySnapshot(f.destination, "sync");
  assert.equal(exclusion(readme.path, "risunest-build-inputs-v1"), "explanatory-document");
  assert.equal(exclusion(readme.path), null);
  metadata.exclusion_rules_version = "unknown";
  writeFileSync(sourcePath, JSON.stringify(metadata));
  assert.throws(() => verifySnapshot(f.destination, "sync"));
});
test("rejects content tampering, extra files, manifest tampering, and nonempty destination", (t) => {
  const f = fixture(t);
  exportSnapshot(f.repo, f.commit, "macos", f.destination);
  const file = path.join(f.destination, "src/main.ts");
  const original = readFileSync(file);
  writeFileSync(file, "bad");
  assert.throws(() => verifySnapshot(f.destination, "macos"), /size mismatch/);
  writeFileSync(file, original);
  const extra = path.join(f.destination, "extra.txt");
  writeFileSync(extra, "synthetic");
  assert.throws(() => verifySnapshot(f.destination, "macos"), /unexpected/);
  rmSync(extra);
  assert.throws(
    () => exportSnapshot(f.repo, f.commit, "macos", f.destination),
    /must be empty/,
  );
  writeFileSync(path.join(f.destination, ".build-lab/files.json"), "{}");
  assert.throws(() => verifySnapshot(f.destination, "macos"), /manifest hash/);
});
test("excludes credentials and real-data-shaped inputs while retaining binary build inputs", () => {
  for (const file of [
    "src/test.db",
    "src/a.p12",
    "src/.env.local",
    "src-tauri/target/a.o",
    "public/save/a.json",
    "src/private.key",
    "AGENTS.md",
    ".codex/config.toml",
    "patches/script.mjs",
    "patches/nested/package.patch",
  ])
    assert(exclusion(file), file);
  for (const file of [
    "src/ts/rpack/rpack_map.bin",
    "src-tauri/fixtures/synthetic.json",
    "src/etc/docs/docs_text.cbs",
    "crates/lib/LICENSE",
    ".env.agent",
    "patches/playwright-core@1.63.0.patch",
    "patches/playwright@1.63.0.patch",
  ])
    assert.equal(exclusion(file), null, file);
});
test("rejects symbolic Git entries instead of copying outside the snapshot", (t) => {
  const f = fixture(t);
  const oid = git(f.repo, ["hash-object", "-w", "--stdin"], {
    input: "../outside",
  })
    .toString()
    .trim();
  git(f.repo, [
    "update-index",
    "--add",
    "--cacheinfo",
    `120000,${oid},src/link`,
  ]);
  git(f.repo, ["commit", "-qm", "test: symbolic input"]);
  const commit = git(f.repo, ["rev-parse", "HEAD"]).toString().trim();
  assert.throws(
    () => exportSnapshot(f.repo, commit, "macos", f.destination),
    /unsupported file mode/,
  );
});

test("snapshot commits retain lane history without changing the shared checkout or index", (t) => {
  const f = fixture(t);
  const lab = path.join(f.root, "lab");
  mkdirSync(lab);
  git(lab, ["init", "-q"]);
  git(lab, ["config", "user.name", "Synthetic Test"]);
  git(lab, ["config", "user.email", "test@example.invalid"]);
  git(lab, [
    "remote",
    "add",
    "origin",
    "https://rsyumi@github.com/rsyumi/risunest-build-lab.git",
  ]);
  writeFileSync(path.join(lab, "LICENSE"), "Synthetic control license");
  git(lab, ["add", "LICENSE"]);
  git(lab, ["commit", "-qm", "test: control"]);
  const before = git(lab, ["rev-parse", "HEAD"]).toString();
  writeFileSync(path.join(lab, "LICENSE"), "Synthetic unrelated edit");
  git(lab, ["add", "LICENSE"]);
  const index = git(lab, ["write-tree"]).toString();
  exportSnapshot(f.repo, f.commit, "macos", f.destination);
  const cli = fileURLToPath(new URL("./commit-snapshot.mjs", import.meta.url));
  const run = () =>
    JSON.parse(
      execFileSync(process.execPath, [
        cli,
        lab,
        f.destination,
        "macos",
      ], { windowsHide: true }).toString(),
    );
  const first = run(),
    second = run();
  assert.equal(first.previous_snapshot, null);
  assert.equal(second.previous_snapshot, first.snapshot_commit);
  assert.equal(git(lab, ["rev-parse", "HEAD"]).toString(), before);
  assert.equal(git(lab, ["write-tree"]).toString(), index);
  assert.equal(
    git(lab, ["rev-list", "--count", second.snapshot_commit]).toString().trim(),
    "2",
  );
  assert.equal(
    git(lab, ["show", `${second.snapshot_commit}:src/main.ts`]).toString(),
    "export const synthetic = true;\n",
  );
  f.put("src/run.sh", "#!/bin/sh\r\n");
  f.put("src/data.bin", Buffer.from([0, 255, 13, 10, 0]));
  git(f.repo, ["add", "--all"]);
  git(f.repo, ["update-index", "--chmod=+x", "src/run.sh"]);
  git(f.repo, ["commit", "-qm", "test: executable and binary inputs"]);
  const commit = git(f.repo, ["rev-parse", "HEAD"]).toString().trim();
  const published = JSON.parse(
    execFileSync(process.execPath, [
      fileURLToPath(new URL("./publish-snapshot.mjs", import.meta.url)),
      f.repo,
      commit,
      "macos",
      lab,
    ], { windowsHide: true }).toString(),
  );
  assert.equal(published.previous_snapshot, second.snapshot_commit);
  rmSync(f.destination, { recursive: true, force: true });
  exportSnapshot(f.repo, commit, "macos", f.destination);
  const staged = run();
  const tree = (name) => git(lab, ["rev-parse", `${name}^{tree}`]).toString();
  assert.equal(tree(published.snapshot_commit), tree(staged.snapshot_commit));
  assert.equal(git(lab, ["write-tree"]).toString(), index);
});
