import { advanceLane, assertBuildLabOrigin, commitInputs } from "./snapshot.mjs";
const [source, commit, lane, repo, ...extra] = process.argv.slice(2);
if (!repo || extra.length)
  throw new Error(
    "Usage: publish-snapshot.mjs SOURCE_REPO FULL_COMMIT macos|ios|linux|sync BUILD_LAB_REPO",
  );
assertBuildLabOrigin(repo);
const { metadata, tree, written } = commitInputs(source, commit, lane, repo);
const result = advanceLane(repo, lane, tree, metadata.source_commit);
console.log(
  JSON.stringify({
    lane,
    snapshot_commit: result.commit,
    source_commit: metadata.source_commit,
    previous_snapshot: result.previous,
    new_blobs: written,
  }),
);
