import { dirname, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { nativeSiblings, nativeSiblingsVariable } from "../scripts/nativeSiblings.mjs";
import { missingSiblingImports } from "./nativeSiblingImports.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

// What leaves the app beside the modules that have a sibling. Local inference (transformers, WebLLM) stays in the page.
const engineModules = [
  /^src\/etc\/o200k_base\.json$/,
  /^src\/ts\/(?:cbs|cbsPure|tokenizer|tokenizer\/gemmaTokenizer)\.ts$/,
  /^src\/ts\/parser\/(?:parser\.svelte|chatML)\.ts$/,
  /^src\/ts\/process\/(?:index\.svelte|scripts|scriptings|triggers|lorebook\.svelte|exampleMessages|stringlize|displayCbsCompiler|cbsArithmetic|infunctions|pyworker)\.ts$/,
  /^src\/ts\/process\/(?:lua(?!DisplayTimeouts)|regex(?!Import|TimeoutScope))[A-Z]\w*\.ts$/,
  /^src\/ts\/process\/memory\/(?:hypamemory|hypamemoryv2|hypav2|hypav3|hanuraiMemory|supaMemory|contextualEmbedding)\.ts$/,
  /^src\/ts\/process\/request\/(?:request|anthropic|google|outputPluginRequest|openAI\/.*)\.ts$/,
  /^src\/ts\/process\/templates\/(?:chatTemplate|jsonSchema)\.ts$/,
  /^src\/ts\/text\/web(?:Engine|Parser)\.ts$/,
  /^(?:wasmoon|markdown-it|@eslint-community\/regexpp|@mlc-ai\/web-tokenizers|@dqbd\/tiktoken)$/,
];

/** A module's path in the repository, or the name of its package. */
export function moduleName(id) {
  const path = id.split("?")[0].replace(/^\0/, "").replaceAll("\\", "/");
  const installed = path.match(/.*\/node_modules\/((?:@[^/]+\/)?[^/]+)/);
  return installed ? installed[1] : relative(root, path).replaceAll("\\", "/");
}
const replacedModules = new Set([...nativeSiblings().keys()].map(moduleName));
export const isEngine = name => replacedModules.has(name) || engineModules.some(pattern => pattern.test(name));

/** Keeps the import graph of the page's build. */
function importGraphPlugin(graph) {
  return {
    name: "native-bundle-graph",
    buildEnd() {
      for (const id of this.getModuleIds()) {
        const { importedIds, dynamicallyImportedIds, code } = this.getModuleInfo(id);
        graph.set(id, { static: importedIds, dynamic: dynamicallyImportedIds, code });
      }
    },
  };
}

/** The size of each module in the page's chunks, and the modules of each worker, by name. */
export function bundledModules(output) {
  const sizes = new Map();
  const workers = [];
  for (const item of output) {
    if (item.type === "chunk") {
      for (const [id, { renderedLength }] of Object.entries(item.modules)) {
        const name = moduleName(id);
        if (renderedLength) sizes.set(name, (sizes.get(name) ?? 0) + renderedLength);
      }
    } else if (/worker[^/]*\.map$/i.test(item.fileName)) {
      const sources = JSON.parse(String(item.source)).sources ?? [];
      workers.push({ worker: item.fileName, modules: [...new Set(sources.map(source => moduleName(resolve(root, "dist/assets", source))))].sort() });
    }
  }
  return { sizes, workers };
}

/** The engine modules left in a build, each with the modules outside the engine that import it, and what only they hold. */
export function remainingEngine(output, graph) {
  const { sizes, workers: allWorkers } = bundledModules(output);
  const workers = allWorkers.map(({ worker, modules }) => ({ worker, engine: modules.filter(isEngine) })).filter(({ engine }) => engine.length);
  const importers = new Map();
  for (const [importer, info] of graph) {
    for (const [kind, ids] of [["static", info.static], ["dynamic", info.dynamic]]) {
      for (const id of ids) {
        const [name, from] = [moduleName(id), moduleName(importer)];
        if (name === from) continue;
        if (!importers.has(name)) importers.set(name, new Map());
        const note = kind === "dynamic" ? "dynamic" : namesAnything(info.code, id) ? "" : "names nothing";
        importers.get(name).set(from, note);
      }
    }
  }
  // Modules nobody listed above that would leave the bundle with the engine.
  const alone = new Map();
  for (let found = true; found;) {
    found = false;
    for (const [name, size] of sizes) {
      if (isEngine(name) || alone.has(name) || !importers.has(name)) continue;
      if (![...importers.get(name).keys()].every(from => isEngine(from) || alone.has(from))) continue;
      alone.set(name, size);
      found = true;
    }
  }
  const modules = [...sizes].filter(([name]) => isEngine(name)).map(([name, size]) => {
    const outside = [...importers.get(name) ?? []].filter(([from]) => !isEngine(from)).sort();
    return { name, size, outside, chain: outside.length ? [] : chainOut(name, importers) };
  }).sort((a, b) => b.size - a.size);
  return { modules, alone, workers };
}

/** The shortest chain of importers from an engine module to one outside the engine. */
function chainOut(name, importers) {
  const seen = new Set([name]);
  for (let chains = [[name]]; chains.length;) {
    const next = chains.flatMap(chain => [...importers.get(chain.at(-1))?.keys() ?? []]
      .filter(from => !seen.has(from) && seen.add(from)).map(from => [...chain, from]));
    const found = next.find(chain => !isEngine(chain.at(-1)));
    if (found) return found.slice(1);
    chains = next;
  }
  return [];
}

/** False when only `import {} from` is left of an import whose names were all types. */
function namesAnything(code, id) {
  if (!code || !id.endsWith(".ts")) return true;
  const base = id.replaceAll("\\", "/").split("/").at(-1).slice(0, -3).replaceAll(".", "\\.");
  const from = `from\\s*["'][^"']*/${base}(?:\\.ts)?["']`;
  return new RegExp(`\\b${from}`).test(code.replace(new RegExp(`\\{\\s*\\}\\s*${from}`, "g"), ""));
}

/** Builds the page with the native siblings. An export a sibling lacks does not end this build. */
export async function buildNativeBundle(mode) {
  process.env[nativeSiblingsVariable] = "1";
  process.env.TAURI_ENV_PLATFORM = mode === "android" ? "android" : "windows";
  const { build } = await import("vite");
  const graph = new Map();
  const result = await build({
    root, mode, logLevel: "silent",
    plugins: [importGraphPlugin(graph)],
    build: {
      write: false, copyPublicDir: false, reportCompressedSize: false, sourcemap: "hidden", minify: false, cssMinify: false,
      rolldownOptions: { shimMissingExports: true },
    },
  });
  return { graph, output: [result].flat().flatMap(({ output }) => output) };
}

async function main() {
  const mode = process.argv[2] ?? "desktop";
  const { output, graph } = await buildNativeBundle(mode);
  const { modules, alone, workers } = remainingEngine(output, graph);
  const kibibytes = size => `${(size / 1024).toFixed(1)} KiB`;
  console.log(`Engine modules in the ${mode} bundle: ${modules.length}, ${kibibytes(modules.reduce((sum, { size }) => sum + size, 0))} before minifying`);
  for (const { name, size, outside, chain } of modules) {
    console.log(`\n${name} (${kibibytes(size)})`);
    if (chain.length) console.log(`  through ${chain.join(" < ")}`);
    for (const [importer, note] of outside) console.log(`  ${importer}${note && ` (${note})`}`);
  }
  for (const { worker, engine } of workers) console.log(`\n${worker}\n  ${engine.join("\n  ")}`);
  console.log(`\nHeld by the engine alone: ${[...alone].map(([name, size]) => `${name} (${kibibytes(size)})`).join(", ") || "nothing else"}`);
  const missing = missingSiblingImports();
  console.log(`\nImports the native siblings do not answer: ${missing.length}`);
  for (const { sibling, name, importer, dynamic } of missing) {
    console.log(`  ${sibling} ${name}: ${importer}${dynamic ? " (dynamic)" : ""}`);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
