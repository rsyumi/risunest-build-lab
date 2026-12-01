import { spawn } from "node:child_process";
import { createServer } from "node:http";
import dns from "node:dns";
import { parseArgs } from "node:util";

const { values } = parseArgs({
  options: {
    binary: { type: "string" },
    runs: { type: "string", default: "4" },
    window: { type: "string", default: "180" },
    spacing: { type: "string", default: "20" },
  },
});
if (!values.binary) throw new Error("Usage: cloudflared-probe.mjs --binary PATH [--runs N] [--window SECONDS] [--spacing SECONDS]");
const runs = Number(values.runs);
const windowMs = Number(values.window) * 1000;
const spacingMs = Number(values.spacing) * 1000;
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

const redact = (value) =>
  String(value)
    .replace(/[a-z0-9-]+\.trycloudflare\.com/gi, "<host>.trycloudflare.com")
    .replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi, "<id>")
    .replace(/\b\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?\b/g, "<ip>")
    .replace(/\[?\b[0-9a-f]{1,4}(?::[0-9a-f]{0,4}){2,7}(?:%[^\s\]]+)?\]?(?::\d+)?/gi, "<ip6>")
    .slice(0, 240);

async function resolverFor(hosts) {
  const addresses = [];
  for (const host of hosts) addresses.push(...(await dns.promises.resolve4(host)));
  const resolver = new dns.promises.Resolver({ timeout: 2000, tries: 1 });
  resolver.setServers(addresses);
  return resolver;
}

const authoritative = await resolverFor(["kevin.ns.cloudflare.com", "marjory.ns.cloudflare.com"]);
const publicResolver = new dns.promises.Resolver({ timeout: 2000, tries: 1 });
publicResolver.setServers(["1.1.1.1"]);
const query = (resolver, host) => resolver.resolve4(host).then(() => "ok", (error) => error.code ?? error.name);

async function probe(index, mode) {
  const token = `probe-${process.pid}-${index}`;
  const server = createServer((_request, response) => response.end(token));
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  const origin = `http://127.0.0.1:${server.address().port}`;
  const started = Date.now();
  const child = spawn(values.binary, ["tunnel", "--no-autoupdate", "--output", "json", "--url", origin], {
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
  });
  let exit = null;
  const exited = new Promise((done) => child.once("exit", (code, signal) => { exit = { code, signal }; done(); }));
  let pending = "";
  let bytes = 0;
  const logs = [];
  let host;
  let registered = false;
  const consume = (chunk) => {
    bytes += chunk.length;
    pending += chunk;
    let cut;
    while ((cut = pending.indexOf("\n")) >= 0) {
      const line = pending.slice(0, cut);
      pending = pending.slice(cut + 1);
      let entry;
      try { entry = JSON.parse(line); } catch { entry = { level: "raw", message: line }; }
      const message = typeof entry.message === "string" ? entry.message : "";
      host ??= /https:\/\/([a-z0-9-]+\.trycloudflare\.com)/.exec(message)?.[1];
      if (message === "Registered tunnel connection") registered = true;
      const kept = { t: Date.now() - started, level: entry.level, message: redact(message) };
      if (entry.error !== undefined) kept.error = redact(entry.error);
      if (logs.length < 80) logs.push(kept);
    }
  };
  child.stdout.on("data", consume);
  child.stderr.on("data", consume);
  const result = { run: index, mode };
  while (Date.now() - started < 90000 && !(host && registered) && !exit) {
    await sleep(100);
    if (host && result.urlMs === undefined) result.urlMs = Date.now() - started;
  }
  if (registered) result.registeredMs = Date.now() - started;
  if (!(host && registered)) {
    result.outcome = exit ? "exited-before-ready" : "not-ready";
    result.exit = exit;
    result.outputBytes = bytes;
    result.logs = logs;
  } else {
    const ready = Date.now();
    const at = () => Date.now() - ready;
    const first = {};
    let osAttempts = 0;
    let osMisses = 0;
    let lastFetch;
    while (at() < windowMs && !exit) {
      const auth = await query(authoritative, host);
      if (auth === "ok") first.authoritative ??= at();
      const cloudflare = await query(publicResolver, host);
      if (cloudflare === "ok") first.publicResolver ??= at();
      if (mode === "immediate" || first.authoritative !== undefined) {
        osAttempts += 1;
        const os = await dns.promises.lookup(host).then(() => "ok", (error) => error.code ?? error.name);
        if (os === "ok") first.os ??= at();
        else {
          osMisses += 1;
          first.osMiss ??= at();
          first.osMissCode ??= os;
        }
        if (os === "ok") {
          lastFetch = await fetch(`https://${host}/`, { signal: AbortSignal.timeout(5000) }).then(
            async (response) => (response.ok && (await response.text()) === token ? "ok" : `http-${response.status}`),
            (error) => error.cause?.code ?? error.name,
          );
          if (lastFetch === "ok") {
            first.proxied = at();
            break;
          }
        }
      }
      await sleep(500);
    }
    result.outcome = first.proxied !== undefined ? "proxied" : exit ? "exited-during-poll" : "not-proxied";
    Object.assign(result, { first, osAttempts, osMisses, lastFetch });
    if (result.outcome !== "proxied") {
      result.exit = exit;
      result.logs = logs.slice(-40);
    }
  }
  if (!exit) child.kill();
  await Promise.race([exited, sleep(10000)]);
  await new Promise((done) => server.close(done));
  return result;
}

const results = [];
for (let index = 1; index <= runs; index += 1) {
  const mode = index % 2 === 1 ? "immediate" : "after-authoritative";
  const result = await probe(index, mode);
  results.push(result);
  console.log(JSON.stringify(result));
  if (index < runs) await sleep(spacingMs);
}
const summary = results.map(({ run, mode, outcome, urlMs, registeredMs, first, osMisses }) => ({ run, mode, outcome, urlMs, registeredMs, first, osMisses }));
console.log(JSON.stringify({ summary }, null, 1));
