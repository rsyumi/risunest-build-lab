import { invoke } from "@tauri-apps/api/core";
import { beginIOSGeneration, getIOSNativeState } from "../../src/ts/iosNative";
import { holdPageAudio } from "../../src/ts/iosPageAudio";
import { beginDeferredMobileBackgroundTask } from "../../src/ts/mobileBackgroundTask";
import { fetchTauriHttpStream } from "../../src/ts/network/tauriHttpStream";
import { updateDeviceSettings } from "../../src/ts/storage/deviceSettings";

/**
 * Keep-alive arms. Each runs the product's generation lease (`beginIOSGeneration`) with the
 * product setting, and reads a loopback stream through the product's native HTTP stream.
 * A `free` arm starts without a tap, from a home-screen launch the test harness does not hold.
 */
export const KEEP_ALIVE_ARMS = {
  "free-product-on": { keepAlive: true, idleTimeoutMs: 60_000, free: true },
  // The same work with the screen locked instead of switching to the home screen.
  "free-product-lock": { keepAlive: true, idleTimeoutMs: 60_000, free: true },
  "free-product-off": { keepAlive: false, idleTimeoutMs: 60_000, free: true },
  // The page cannot play audio, so it stops in the background while the app plays on.
  "free-product-nopage": { keepAlive: true, idleTimeoutMs: 60_000, free: true },
  // The response ends about 95 s into the departure, so the lease ends while the app is away.
  "free-product-short": { keepAlive: true, idleTimeoutMs: 60_000, free: true, streamSeconds: 120 },
  // A deferred hold (routine work) runs when the app leaves; the page starts its audio only once hidden.
  "free-deferred-cold": { keepAlive: true, idleTimeoutMs: 60_000, free: true, deferred: "cold" },
  // The same, with the page audio already running before the departure.
  "free-deferred-warm": { keepAlive: true, idleTimeoutMs: 60_000, free: true, deferred: "warm" },
  // A kept response runs beside the routine work and ends about 35 s into the departure.
  "free-deferred-after-response": { keepAlive: true, idleTimeoutMs: 60_000, free: true, deferred: "after-response" },
  // Routine work begins about 1 s after a kept response ends, about 35 s into the departure.
  "free-deferred-chained": { keepAlive: true, idleTimeoutMs: 60_000, free: true, deferred: "chained" },
  // On screen: speech that the page starts during a response plays on after the response ends.
  "free-speech-on": { keepAlive: true, idleTimeoutMs: 0, free: true, speech: true },
  "free-speech-off": { keepAlive: false, idleTimeoutMs: 0, free: true, speech: true },
  // Stays on screen: continued processing with progress that stops at the last stage.
  "foreground-stall": { keepAlive: false, idleTimeoutMs: 0, free: false },
} as const;
type ArmOptions = {
  keepAlive: boolean;
  idleTimeoutMs: number;
  free: boolean;
  streamSeconds?: number;
  deferred?: "cold" | "warm" | "after-response" | "chained";
  speech?: boolean;
};

/**
 * Plays a 12 s tone the way the product's TTS does (a new context, a buffer source started at once)
 * while a response runs on screen, ends the response 3 s into it, and samples the speech until it is over.
 */
async function speechAfterResponse(arm: string) {
  const started = performance.now();
  const since = () => Math.round(performance.now() - started);
  const lease = await beginIOSGeneration();
  const begun = await getIOSNativeState();
  await pause(3_000);
  const speech = new AudioContext();
  const events: [number, string][] = [];
  speech.addEventListener("statechange", () => events.push([since(), speech.state]));
  const buffer = speech.createBuffer(1, speech.sampleRate * 12, speech.sampleRate);
  const data = buffer.getChannelData(0);
  for (let index = 0; index < data.length; index++)
    data[index] = Math.sin((2 * Math.PI * 440 * index) / speech.sampleRate) * 0.001;
  const source = speech.createBufferSource();
  source.buffer = buffer;
  source.connect(speech.destination);
  let endedAt: number | null = null;
  source.onended = () => { endedAt = since(); };
  const speechStartedAt = since();
  source.start();
  await pause(3_000);
  const disposeAt = since();
  await lease.dispose(true);
  const afterDispose = await getIOSNativeState();
  const samples: [number, string, number][] = [];
  while (since() < 22_000) {
    samples.push([since(), speech.state, Math.round(speech.currentTime * 1000)]);
    await pause(250);
  }
  void speech.close();
  return {
    arm,
    visible: document.visibilityState,
    begunBackgroundAudio: begun.backgroundAudio,
    afterDisposeBackgroundAudio: afterDispose.backgroundAudio,
    speechStartedAt,
    disposeAt,
    endedAt,
    events,
    samples,
  };
}

/** A deferred hold that begins once `start` resolves; the stream it covers runs from the outset. */
function laterLease(start: Promise<void>) {
  const controller = new AbortController();
  let task: Awaited<ReturnType<typeof beginDeferredMobileBackgroundTask>> | undefined;
  const begun = start.then(async () => {
    task = await beginDeferredMobileBackgroundTask("generation");
    task.signal?.addEventListener("abort", () => controller.abort(task!.signal!.reason), { once: true });
  });
  return {
    begun,
    signal: controller.signal,
    expired: () => task?.expired?.() ?? false,
    progress: (_stage: number) => {},
    dispose: async (success?: boolean) => { await begun; await task?.dispose(success); },
  };
}

/** The product generation lease, or a deferred hold behind the same shape. */
async function beginLease(options: ArmOptions) {
  if (!options.deferred) return beginIOSGeneration();
  const task = await beginDeferredMobileBackgroundTask("generation");
  return {
    signal: task.signal,
    expired: () => task.expired?.() ?? false,
    progress: (_stage: number) => {},
    dispose: (success?: boolean) => task.dispose(success),
  };
}
export type KeepAliveArm = keyof typeof KEEP_ALIVE_ARMS;

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
const STREAM_SECONDS = 330;
const HARD_LIMIT_MS = 420_000;
const FOREGROUND_MS = 130_000;

/** Records the page audio the product starts, which the product does not expose. */
function recordPageAudio() {
  const Base = window.AudioContext;
  const record = {
    created: 0,
    resumes: 0,
    firstRunningMs: null as number | null,
    states: {} as Record<string, number>,
  };
  let latest: AudioContext | null = null;
  class Recorded extends Base {
    constructor(options?: AudioContextOptions) {
      super(options);
      record.created++;
      latest = this;
    }
    override resume() {
      record.resumes++;
      return super.resume();
    }
  }
  window.AudioContext = Recorded;
  return {
    record,
    state: () => latest?.state ?? "none",
    restore: () => {
      window.AudioContext = Base;
    },
  };
}

/** Measures whether the page, the app process and a native stream keep running in the background. */
export async function keepAliveContract(
  arm: KeepAliveArm,
  status: (text: string) => void,
  progress: (result: unknown) => Promise<unknown>,
) {
  const options: ArmOptions = KEEP_ALIVE_ARMS[arm];
  updateDeviceSettings({ iosKeepAliveDuringTasks: options.keepAlive });
  if (options.speech) return speechAfterResponse(arm);
  const pageAudio = recordPageAudio();
  if (arm === "free-product-nopage")
    Object.assign(window, { AudioContext: undefined, webkitAudioContext: undefined });
  const native = await invoke<{ port: number }>("ios_bench_keepalive_start", {
    seconds: options.streamSeconds ?? STREAM_SECONDS,
  });
  const releaseWarm = options.deferred === "warm" ? holdPageAudio() : undefined;
  const chained = options.deferred === "chained";
  const response = options.deferred === "after-response" || chained ? await beginIOSGeneration() : undefined;
  let responseEndedAt: number | null = null;
  let chainBeganAt: number | null = null;
  let endResponse!: () => void;
  const responseEnded = new Promise<void>((resolve) => { endResponse = resolve; });
  const later = chained ? laterLease(responseEnded.then(async () => { await pause(1_000); })) : undefined;
  const lease = later ?? await beginLease(options);
  const leaseStartedAt = performance.now();
  const initialState = await getIOSNativeState();
  const started = performance.now();
  const since = () => Math.round(performance.now() - started);
  let hiddenAt: number | null = null;
  let visibleAgainAt: number | null = null;
  const onVisibility = () => {
    if (document.hidden) hiddenAt ??= since();
    else if (hiddenAt !== null) visibleAgainAt ??= since();
  };
  document.addEventListener("visibilitychange", onVisibility);
  if (response)
    setTimeout(() => void response.dispose(true).then(() => { responseEndedAt = since(); endResponse(); }), 60_000);
  void later?.begun.then(() => { chainBeganAt = since(); });

  let characters = 0;
  const stream = {
    chunks: 0,
    hiddenChunks: 0,
    maxGapMs: 0,
    longGaps: [] as [number, number][],
    done: false,
    error: null as string | null,
    errorAt: null as number | null,
    doneAt: null as number | null,
    disposedAt: null as number | null,
  };
  const streamTask = (async () => {
    try {
      const response = await fetchTauriHttpStream({
        url: `http://127.0.0.1:${native.port}/`,
        method: "GET",
        headers: {},
        signal: lease.signal,
        idleTimeoutMs: options.idleTimeoutMs,
      });
      const reader = response.body!.getReader();
      let last = performance.now();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        const now = performance.now();
        const gap = now - last;
        last = now;
        stream.chunks++;
        if (document.hidden) stream.hiddenChunks++;
        stream.maxGapMs = Math.max(stream.maxGapMs, Math.round(gap));
        if (gap > 3_000) stream.longGaps.push([since(), Math.round(gap)]);
        characters += value?.length ?? 0;
      }
      stream.done = true;
      stream.doneAt = since();
      if (options.streamSeconds) {
        // The product ends the lease as soon as the response ends.
        await lease.dispose(true);
        stream.disposedAt = since();
      }
    } catch (error) {
      stream.error = error instanceof Error ? error.name : "error";
      stream.errorAt = since();
    }
  })();

  const ticks = { total: 0, hidden: 0, maxGapMs: 0, longGaps: [] as [number, number][] };
  const samples: unknown[] = [];
  let previous = performance.now();
  status("keepalive-ready");
  while (since() < HARD_LIMIT_MS) {
    await pause(250);
    const now = performance.now();
    const gap = now - previous;
    previous = now;
    ticks.total++;
    if (document.hidden) ticks.hidden++;
    ticks.maxGapMs = Math.max(ticks.maxGapMs, Math.round(gap));
    if (gap > 1_000) ticks.longGaps.push([since(), Math.round(gap)]);
    const audioState = (document.hidden ? "hidden-" : "visible-") + pageAudio.state();
    pageAudio.record.states[audioState] = (pageAudio.record.states[audioState] ?? 0) + 1;
    if (pageAudio.record.firstRunningMs === null && pageAudio.state() === "running")
      pageAudio.record.firstRunningMs = Math.round(performance.now() - leaseStartedAt);
    // Written as it runs, so a run that never returns to the screen still leaves evidence.
    if (ticks.total % 40 === 0)
      void progress({ at: since(), hidden: document.hidden, ticks: { ...ticks, longGaps: ticks.longGaps.length }, characters, audio: pageAudio.state() }).catch(() => {});
    // The product reports a generation's stage only when it changes.
    lease.progress(since() < 10_000 ? 1 : since() < 20_000 ? 2 : 3);
    if (ticks.total % 40 === 0) {
      const state = await getIOSNativeState().catch(() => null);
      samples.push({ at: since(), hidden: document.hidden, expired: lease.expired(), state });
    }
    if (!options.free && since() > FOREGROUND_MS) break;
    // Finish a few seconds after the app is brought back.
    if (visibleAgainAt !== null && since() - visibleAgainAt > 3_000) break;
  }
  document.removeEventListener("visibilitychange", onVisibility);
  const beforeEnd = await getIOSNativeState();
  const expired = lease.expired();
  const abortReason = lease.signal?.aborted ? String((lease.signal.reason as Error)?.name ?? lease.signal.reason) : null;
  await lease.dispose(true);
  releaseWarm?.();
  await response?.dispose(true);
  pageAudio.restore();
  const nativeTicks = await invoke("ios_bench_keepalive_take");
  await Promise.race([streamTask, pause(1_000)]);
  return {
    arm,
    options,
    hiddenAt,
    visibleAgainAt,
    responseEndedAt,
    chainBeganAt,
    expired,
    abortReason,
    js: ticks,
    native: nativeTicks,
    stream,
    characters,
    pageAudio: { ...pageAudio.record, afterEnd: pageAudio.state() },
    initialState,
    samples,
    beforeEnd,
    finalState: await getIOSNativeState(),
  };
}
