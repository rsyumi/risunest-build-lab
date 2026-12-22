import { existsSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import ts from "typescript";
import { nativeSiblings } from "../scripts/nativeSiblings.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const slashes = path => path.replaceAll("\\", "/");
// A Svelte component joins the program as its scripts alone, under this name beside the component.
const scriptSuffix = ".script.ts";

/** Blanks everything outside the scripts, so positions stay those of the component. */
function componentScripts(source) {
  let text = "";
  let end = 0;
  const blank = part => part.replace(/[^\r\n]/g, " ");
  for (const match of source.matchAll(/(<script\b[^>]*>)([\s\S]*?)<\/script>/g)) {
    const start = match.index + match[1].length;
    text += blank(source.slice(end, start)) + match[2];
    end = start + match[2].length;
  }
  return text + blank(source.slice(end));
}

/**
 * The value imports, static and dynamic, that name an export a native sibling does not have, in every module the entry
 * reaches. The bundler reports the static ones too, and never the dynamic ones.
 */
export function missingSiblingImports(entry = join(root, "src/main.ts"), siblings = nativeSiblings()) {
  const { config } = ts.readConfigFile(join(root, "tsconfig.json"), ts.sys.readFile);
  const { options } = ts.parseJsonConfigFileContent({ ...config, include: [], files: [entry] }, ts.sys, root);
  const host = ts.createCompilerHost(options);
  const cache = ts.createModuleResolutionCache(root, name => name, options);
  const siblingFiles = new Set(siblings.values());
  const component = file => file.endsWith(`.svelte${scriptSuffix}`) && file.slice(0, -scriptSuffix.length);

  const { fileExists, readFile, getSourceFile } = host;
  host.fileExists = file => fileExists(component(file) || file);
  host.readFile = file => component(file) ? componentScripts(readFile(component(file))) : readFile(file);
  host.getSourceFile = (file, ...rest) => component(file)
    ? ts.createSourceFile(file, host.readFile(file), rest[0], true) : getSourceFile(file, ...rest);

  const resolveImport = (specifier, importer) => {
    const direct = specifier.startsWith(".") ? resolve(dirname(importer), specifier) : join(root, specifier);
    if (specifier.endsWith(".svelte") && existsSync(direct)) {
      return { resolvedFileName: slashes(direct) + scriptSuffix, extension: ".ts", isExternalLibraryImport: false };
    }
    const { resolvedModule } = ts.resolveModuleName(specifier, importer, options, host, cache);
    const sibling = resolvedModule && siblings.get(slashes(resolvedModule.resolvedFileName));
    // A sibling reads the types of the module it replaces.
    return sibling && sibling !== slashes(importer) ? { ...resolvedModule, resolvedFileName: sibling } : resolvedModule;
  };
  host.resolveModuleNameLiterals = (literals, importer) =>
    literals.map(({ text }) => ({ resolvedModule: resolveImport(text, importer) }));

  const program = ts.createProgram({ rootNames: [entry], options, host });
  const checker = program.getTypeChecker();
  const missing = [];
  // The program also holds modules that only a type import reaches. The bundle does not.
  const reached = new Set([slashes(entry)]);
  for (const path of reached) {
    const file = program.getSourceFile(path);
    if (!file || file.isDeclarationFile || program.isSourceFileFromExternalLibrary(file)) continue;
    const add = (sibling, name, position, dynamic) => missing.push({
      sibling: slashes(relative(root, sibling)), name, dynamic,
      importer: `${slashes(relative(root, component(file.fileName) || file.fileName))}:${file.getLineAndCharacterOfPosition(position).line + 1}`,
    });
    const reach = (specifier, isTypeOnly) => {
      const target = isTypeOnly ? undefined : resolveImport(specifier, file.fileName)?.resolvedFileName;
      if (target) reached.add(target);
      return target;
    };
    let reachesDynamically = false;
    const visit = node => {
      if ((ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) && node.moduleSpecifier) {
        const target = reach(node.moduleSpecifier.text, (ts.isImportDeclaration(node) ? node.importClause : node)?.isTypeOnly);
        if (!siblingFiles.has(target)) return;
        const exported = new Set(checker.getExportsOfModule(checker.getSymbolAtLocation(program.getSourceFile(target))).map(({ name }) => name));
        const names = ts.isImportDeclaration(node) ? node.importClause?.namedBindings : node.exportClause;
        if (node.importClause?.name && !exported.has("default")) add(target, "default", node.getStart(file), false);
        for (const element of names?.elements ?? []) {
          const name = (element.propertyName ?? element.name).text;
          if (!element.isTypeOnly && !exported.has(name)) add(target, name, element.getStart(file), false);
        }
      } else if (ts.isCallExpression(node) && node.expression.kind === ts.SyntaxKind.ImportKeyword && ts.isStringLiteralLike(node.arguments[0])) {
        if (siblingFiles.has(reach(node.arguments[0].text))) reachesDynamically = true;
      } else if (ts.isNamespaceImport(node)) {
        reachesDynamically = true;
      }
      ts.forEachChild(node, visit);
    };
    visit(file);
    if (!reachesDynamically) continue;
    for (const { code, messageText, start } of program.getSemanticDiagnostics(file)) {
      const message = ts.flattenDiagnosticMessageText(messageText, " ");
      const match = [2339, 2551].includes(code) && message.match(/'([^']+)' does not exist on type 'typeof import\("([^"]+\.native)"\)'/);
      if (match) add(`${match[2]}.ts`, match[1], start, true);
    }
  }
  return missing;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const missing = missingSiblingImports();
  for (const { sibling, name, importer, dynamic } of missing) {
    console.log(`${sibling} has no ${name}: ${importer}${dynamic ? " (dynamic)" : ""}`);
  }
  console.log(`${missing.length} missing exports`);
  process.exitCode = missing.length ? 1 : 0;
}
