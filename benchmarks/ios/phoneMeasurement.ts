import { invoke } from "@tauri-apps/api/core";
import { check, pause } from "./contracts";
import { initializeIOSNative } from "../../src/ts/iosNative";
import { installPageTools } from "../../tests/native/app-run/page.mjs";
import { installPhoneSteps } from "../phone/page.mjs";

type Request = { at: number; readMs: number; bytes: number; sent: number; ended: number | null; closed: boolean };
const say = (at: string, value: unknown) => invoke("ios_bench_phone_say", { at, value });
const mark = (at: string) => invoke("ios_bench_phone_mark", { at });
const requests = () => invoke<Request[]>("ios_bench_phone_requests");
const plan = (label: string, words = 40, delayMs = 20) => invoke("ios_bench_phone_plan", { label, words, delayMs });

async function step(name: string, args: Record<string, unknown> = {}) {
  const phone = (globalThis as unknown as { __phone: { run(name: string, args: object): Promise<string> } }).__phone;
  const value = JSON.parse(await phone.run(name, args));
  await say(name, value);
  check(!value.error, value.error);
  return value;
}
async function rest(at: string) {
  await pause(8_000);
  await mark(at);
}

/** One send with its reply. A send that the app refuses is a result. */
async function send(text: string, label: string) {
  const before = (await requests()).length;
  await plan(label);
  const { at } = await step("send", { text });
  const { end } = await step("settled", { label });
  const request = (await requests())[before];
  if (request) await say("request", { afterMs: request.at - at, readMs: request.readMs, bytes: request.bytes });
  check(end !== "reply" || request, "A reply without a request");
}

const phases: Record<string, () => Promise<void>> = {
  "phone-files": async () => {
    await step("open", { id: "files", shown: "C0002z" });
    await rest("files open");
    await send("What do you hear?", "HEARD");
    await mark("files sent");
    await rest("files rest");
    await step("stored", { id: "files" });
    // The history sends the files once more.
    await send("And what else?", "AGAIN");
    await mark("files sent again");
    await rest("files rest again");
  },
  "phone-sends": async () => {
    await step("open", { id: "long", shown: "A1999z" });
    await rest("2,000 messages open");
    for (let index = 1; index <= 10; index++) {
      await send(`Synthetic question ${index}?`, `REPLY${String(index).padStart(3, "0")}E`);
      await mark(`send ${index}`);
    }
    await rest("sends rest");
    await pause(30_000);
    await mark("sends idle");
    await step("stored", { id: "long" });
    // A reply that is stopped keeps what has arrived.
    await step("open", { id: "short", shown: "B0005z" });
    await plan("STOPPED", 600, 50);
    await step("send", { text: "Tell me a long story." });
    await step("shown", { label: "STOPPED" });
    await pause(3_000);
    await step("stop");
    await pause(1_000);
    const last = (await requests()).at(-1)!;
    await say("stopped request", { sent: last.sent, closed: last.closed });
    await step("stored", { id: "short" });
    await send("One more question.", "AFTERWARDS");
    await step("stored", { id: "short" });
  },
  // The replies are there after a new start.
  "phone-again": async () => {
    await step("stored", { id: "long" });
    await step("stored", { id: "short" });
    await step("stored", { id: "files" });
  },
};

/** The product app on a synthetic library, used as a person does, with the memory of its processes. The process ends with the phase. */
export async function phoneMeasurement(phase: string) {
  const { port, again } = await invoke<{ port: number; again: boolean }>("ios_bench_phone_start");
  try {
    check(!again, "The system ended the process of the page");
    installPageTools();
    installPhoneSteps();
    if (phase.startsWith("phone-seed-")) {
      await step("seed", { origin: `http://127.0.0.1:${port}`, files: Number(phase.slice("phone-seed-".length)), bytes: 15_000_000 });
    } else {
      const from = performance.now();
      const { createNativeDeviceSettings } = await import("../../src/ts/storage/nativeDeviceSettings");
      await createNativeDeviceSettings().set("risunest_tos_v1", "true");
      await initializeIOSNative();
      document.getElementById("benchmark")!.remove();
      await (await import("../../src/main")).default;
      await step("ready");
      await say("started", { ms: Math.round(performance.now() - from) });
      await rest("start");
      await phases[phase]();
      await step("state");
    }
    await say("finished", {});
  } catch (error) {
    await say("failed", String(error instanceof Error ? error.message : error).slice(0, 1200));
  }
  await pause(500);
  await invoke("ios_bench_phone_end");
}
