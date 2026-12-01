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

async function probe(index) {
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
  const result = { run: index };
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
    const tally = () => ({ first: undefined, misses: 0, firstMissCode: undefined, lastCode: undefined });
    const seen = { authoritative: tally(), publicResolver: tally(), fetch: tally() };
    const note = (entry, code) => {
      entry.lastCode = code;
      if (code === "ok") entry.first ??= at();
      else {
        entry.misses += 1;
        entry.firstMissCode ??= code;
      }
    };
    let done = false;
    const resolvers = (async () => {
      while (!done && at() < windowMs && !exit) {
        const [auth, pub] = await Promise.all([query(authoritative, host), query(publicResolver, host)]);
        note(seen.authoritative, auth);
        note(seen.publicResolver, pub);
        await sleep(1000);
      }
    })();
    while (at() < windowMs && !exit) {
      const code = await fetch(`https://${host}/`, { signal: AbortSignal.timeout(5000) }).then(
        async (response) => (response.ok && (await response.text()) === token ? "ok" : `http-${response.status}`),
        (error) => error.cause?.code ?? error.code ?? error.name,
      );
      note(seen.fetch, code);
      if (code === "ok") break;
      await sleep(500);
    }
    done = true;
    await resolvers;
    result.outcome = seen.fetch.first !== undefined
      ? seen.fetch.first <= 60000 ? "proxied" : "proxied-after-60s"
      : exit ? "exited-during-poll" : "not-proxied";
    Object.assign(result, seen);
    if (seen.fetch.first === undefined) {
      result.exit = exit;
      result.logs = logs.slice(-40);
    }
  }
  if (!exit) child.kill();
  await Promise.race([exited, sleep(10000)]);
  await new Promise((done) => server.close(done));
  return result;
}

const soa = await authoritative.resolveSoa("trycloudflare.com").then(({ minttl }) => ({ minttl }), (error) => ({ error: error.code ?? error.name }));
console.log(JSON.stringify({ soa }));
const results = [];
for (let index = 1; index <= runs; index += 1) {
  const result = await probe(index);
  results.push(result);
  console.log(JSON.stringify(result));
  if (index < runs) await sleep(spacingMs);
}
const summary = results.map(({ run, outcome, urlMs, registeredMs, authoritative: a, fetch: f }) => ({ run, outcome, urlMs, registeredMs, authoritativeMs: a?.first, fetchMs: f?.first, fetchMisses: f?.misses }));
console.log(JSON.stringify({ summary }, null, 1));
