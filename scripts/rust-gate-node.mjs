import { spawnSync } from "node:child_process";
import { access } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const root = process.cwd();
const excluded = [];
const skipped = [];
const args = process.argv.slice(2);
for (let index = 0; index < args.length; index += 2) {
  const value = args[index + 1];
  if (value === undefined) throw new Error(`${args[index]} needs a value`);
  if (args[index] === "--exclude") excluded.push(value.replaceAll("\\", "/"));
  else if (args[index] === "--skip") skipped.push(value);
  else throw new Error(`unknown argument ${args[index]}`);
}
const { discoverNodeTestEntries, discoverTestEntries, nodeTestExceptions, selectNodeTests } = await import(
  pathToFileURL(resolve(root, "tests/suiteOwnership.mjs")).href
);
const files = await (discoverNodeTestEntries ? discoverNodeTestEntries(root, false) : discoverTestEntries(root, "tests"));
for (const path of nodeTestExceptions) {
  await access(resolve(root, path));
  if (!files.includes(path)) files.push(path);
}
const selected = selectNodeTests(files, "node");
for (const path of excluded)
  if (!selected.includes(path)) throw new Error(`${path} is not a selected Node test file`);
const kept = selected.filter((path) => !excluded.includes(path));
console.log(`Running ${kept.length} of ${selected.length} Node test files, leaving out ${excluded.length} files and ${skipped.length} named tests`);
const escape = (text) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
const result = spawnSync(
  process.execPath,
  ["--test", ...skipped.map((name) => `--test-skip-pattern=^${escape(name)}$`), ...kept],
  { cwd: root, stdio: "inherit", windowsHide: true },
);
if (result.error) throw result.error;
process.exitCode = result.status ?? 1;
