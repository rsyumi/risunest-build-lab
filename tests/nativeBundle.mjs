import { dirname, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { nativeSiblingsVariable } from "../scripts/nativeSiblings.mjs";
import { missingSiblingImports } from "./nativeSiblingImports.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

// Local inference (transformers, WebLLM) stays in the page and is not listed.
const engineModules = [
  /^src\/ts\/(?:cbs|cbsPure|cbsHistoryAccess|tokenizer|tokenizer\/gemmaTokenizer)\.ts$/,
  /^src\/ts\/parser\/(?:parser\.svelte|chatML)\.ts$/,
  /^src\/ts\/process\/(?:index\.svelte|scripts|scriptings|triggers|lorebook\.svelte|exampleMessages|stringlize|displayCbsCompiler|pyworker)\.ts$/,
  /^src\/ts\/process\/(?:lua(?!DisplayTimeouts)|regex(?!Import))[A-Z]\w*\.ts$/,
  /^src\/ts\/process\/memory\/(?:hypamemory|hypamemoryv2|hypav2|hypav3|hanuraiMemory|supaMemory|contextualEmbedding)\.ts$/,
  /^src\/ts\/process\/request\/(?:request|anthropic|google|outputPluginRequest|openAI\/.*)\.ts$/,
  /^src\/ts\/process\/templates\/(?:chatTemplate|jsonSchema)\.ts$/,
  /\/node_modules\/(?:wasmoon|markdown-it|@mlc-ai\/web-tokenizers|@dqbd\/tiktoken)\//,
  /o200k_base/,
];

const pathOf = id => {
  const path = relative(root, id.split("?")[0].replace(/^\0/, "")).replaceAll("\\", "/");
  // pnpm's store path hides the package name.
  return path.replace(/^(?:\.\.\/)*node_modules\/\.pnpm\/[^/]+(?=\/node_modules\/)/, "");
};
export const isEngineModule = id => engineModules.some(pattern => pattern.test(pathOf(id)));

/** Keeps the import graph of the page's build. */
function importGraphPlugin(graph) {
  return {
    name: "native-bundle-graph",
    buildEnd() {
      for (const id of this.getModuleIds()) {
        const { importedIds, dynamicallyImportedIds, isEntry, code } = this.getModuleInfo(id);
        graph.set(id, { static: importedIds, dynamic: dynamicallyImportedIds, isEntry, code });
      }
    },
  };
}

/** The engine modules left in a build, each with the modules outside the engine that hold it. */
export function remainingEngine(output, graph) {
  const bytes = new Map();
  const workers = [];
  for (const item of output) {
    if (item.type === "chunk") {
      for (const [id, { renderedLength }] of Object.entries(item.modules)) {
        if (renderedLength && isEngineModule(id)) bytes.set(id, (bytes.get(id) ?? 0) + renderedLength);
      }
    } else if (/worker[^/]*\.map$/i.test(item.fileName)) {
      const engine = (JSON.parse(String(item.source)).sources ?? [])
        .map(source => resolve(root, "dist/assets", source)).filter(isEngineModule).map(pathOf);
      if (engine.length) workers.push({ worker: item.fileName, engine: [...new Set(engine)].sort() });
    }
  }
  const importers = new Map();
  for (const [importer, info] of graph) {
    for (const kind of ["static", "dynamic"]) {
      for (const id of info[kind]) importers.set(id, [...importers.get(id) ?? [], { importer, kind }]);
    }
  }
  const modules = [...bytes].map(([id, size]) => {
    // The shortest way out of the engine, and every importer already outside it.
    const outside = (importers.get(id) ?? []).filter(({ importer }) => !isEngineModule(importer));
    let chain = [];
    const seen = new Set([id]);
    for (let paths = [[id]]; paths.length && !chain.length;) {
      const next = [];
      for (const path of paths) {
        for (const { importer } of importers.get(path.at(-1)) ?? []) {
          if (seen.has(importer)) continue;
          seen.add(importer);
          if (!isEngineModule(importer)) { chain = [...path, importer]; break; }
          next.push([...path, importer]);
        }
        if (chain.length) break;
      }
      paths = next;
    }
    return {
      id: pathOf(id), size, chain: chain.map(pathOf),
      outside: outside.map(({ importer, kind }) => ({
        importer: pathOf(importer), kind, namesNothing: kind === "static" && !namesAnything(graph.get(importer).code, id),
      })).sort((a, b) => a.importer.localeCompare(b.importer)),
    };
  }).sort((a, b) => b.size - a.size);
  return { modules, workers };
}

/** False when only `import {} from` is left of an import whose names were all types. */
function namesAnything(code, id) {
  const base = id.replaceAll("\\", "/").split("/").at(-1).replace(/\.ts$/, "").replaceAll(".", "\\.");
  const specifier = `["'][^"']*/${base}(?:\\.ts)?["']`;
  if (!code) return true;
  return new RegExp(`(?:\\}|\\w)\\s*from\\s*${specifier}`).test(code.replace(new RegExp(`(?:import|export)\\s*\\{\\s*\\}\\s*from\\s*${specifier}`, "g"), ""));
}

async function main() {
  const mode = process.argv[2] ?? "desktop";
  process.env[nativeSiblingsVariable] = "1";
  process.env.TAURI_ENV_PLATFORM = mode === "android" ? "android" : "windows";
  const { build } = await import("vite");
  const graph = new Map();
  const result = await build({
    root, mode, logLevel: "silent",
    plugins: [importGraphPlugin(graph)],
    build: {
      write: false, copyPublicDir: false, reportCompressedSize: false, sourcemap: "hidden", minify: false,
      // The missing exports are listed below instead of ending the build.
      rolldownOptions: { shimMissingExports: true },
    },
  });
  const { modules, workers } = remainingEngine([result].flat().flatMap(({ output }) => output), graph);
  console.log(`Engine modules in the ${mode} bundle: ${modules.length}, ${Math.round(modules.reduce((sum, { size }) => sum + size, 0) / 1024)} KiB before minifying`);
  for (const { id, size, chain, outside } of modules) {
    console.log(`\n${id} (${(size / 1024).toFixed(1)} KiB)`);
    if (!outside.length) console.log(`  through ${chain.slice(1).join(" < ") || "nothing outside the engine"}`);
    for (const { importer, kind, namesNothing } of outside) {
      console.log(`  ${importer}${kind === "dynamic" ? " (dynamic)" : namesNothing ? " (names nothing)" : ""}`);
    }
  }
  for (const { worker, engine } of workers) console.log(`\n${worker}\n  ${engine.join("\n  ")}`);
  const missing = missingSiblingImports();
  console.log(`\nImports the native siblings do not answer: ${missing.length}`);
  for (const { sibling, name, importer, dynamic } of missing) {
    console.log(`  ${sibling} ${name}: ${importer}${dynamic ? " (dynamic)" : ""}`);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) await main();
