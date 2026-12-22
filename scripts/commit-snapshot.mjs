import assert from "node:assert/strict";
import { mkdtempSync, rmSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { advanceLane, assertBuildLabOrigin, git, verifySnapshot } from "./snapshot.mjs";

const [repo, snapshot, lane, ...extra] = process.argv.slice(2);
assert(
  snapshot && lane && !extra.length,
  "Usage: commit-snapshot.mjs BUILD_LAB_REPO EXPORTED_SNAPSHOT macos|ios|linux|sync",
);
const metadata = verifySnapshot(snapshot, lane);
assertBuildLabOrigin(repo);
const temporary = mkdtempSync(path.join(tmpdir(), "build-lab-index-"));
const env = {
  ...process.env,
  GIT_INDEX_FILE: path.join(temporary, "index"),
  GIT_WORK_TREE: path.resolve(snapshot),
};
const run = (args) =>
  git(repo, ["-c", "core.autocrlf=false", ...args], { env });
try {
  run(["read-tree", "--empty"]);
  run(["add", "--all", "--force", "--", "."]);
  const manifest = JSON.parse(
    readFileSync(path.join(snapshot, ".build-lab/files.json")),
  );
  for (const entry of manifest.included.filter((f) => f.mode === "100755"))
    run(["update-index", "--chmod=+x", "--", entry.path]);
  const tree = run(["write-tree"]).toString().trim();
  const { commit, previous } = advanceLane(repo, lane, tree, metadata.source_commit);
  console.log(
    JSON.stringify({
      lane,
      snapshot_commit: commit,
      source_commit: metadata.source_commit,
      previous_snapshot: previous,
    }),
  );
} finally {
  assert(
    path
      .resolve(temporary)
      .startsWith(path.resolve(tmpdir()) + path.sep + "build-lab-index-"),
  );
  rmSync(temporary, { recursive: true, force: true });
}
