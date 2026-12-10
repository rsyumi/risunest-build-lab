import { invoke } from "@tauri-apps/api/core";
import { beginIOSGeneration, getIOSNativeState } from "../../src/ts/iosNative";
import { fetchTauriHttpStream } from "../../src/ts/network/tauriHttpStream";

export type KeepAliveArm =
  | "none"
  | "native"
  | "native-web"
  | "web-playback"
  | "element"
  | "nocontinued"
  | "free-none"
  | "free-native";

export interface KeepAliveOptions {
  continued: boolean;
  keepAliveAudio: boolean;
  liveActivity: boolean;
  page: "web" | "web-playback" | "element" | null;
  /** Started without a tap after a home-screen launch the test harness does not hold. */
  free: boolean;
}

export const KEEP_ALIVE_ARMS: Record<KeepAliveArm, KeepAliveOptions> = {
  none: { continued: true, keepAliveAudio: false, liveActivity: true, page: null, free: false },
  native: { continued: true, keepAliveAudio: true, liveActivity: true, page: null, free: false },
  "native-web": { continued: true, keepAliveAudio: true, liveActivity: true, page: "web", free: false },
  "web-playback": { continued: true, keepAliveAudio: true, liveActivity: true, page: "web-playback", free: false },
  element: { continued: true, keepAliveAudio: false, liveActivity: true, page: "element", free: false },
  nocontinued: { continued: false, keepAliveAudio: false, liveActivity: true, page: null, free: false },
  "free-none": { continued: false, keepAliveAudio: false, liveActivity: false, page: null, free: true },
  "free-native": { continued: false, keepAliveAudio: true, liveActivity: false, page: null, free: true },
};

export interface PageAudio {
  kind: string;
  audioSessionType: string | null;
  state(): string;
  stop(): void;
  states: Record<string, number>;
}

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
const STREAM_SECONDS = 240;
const HARD_LIMIT_MS = 300_000;
const TONE_HZ = 20;
const TONE_AMPLITUDE = 0.002;

/** One second of a 20 Hz tone far below hearing, as 16-bit mono WAV. */
function toneWav(sampleRate = 8_000): Blob {
  const bytes = new DataView(new ArrayBuffer(44 + sampleRate * 2));
  const text = (offset: number, value: string) =>
    [...value].forEach((char, index) => bytes.setUint8(offset + index, char.charCodeAt(0)));
  text(0, "RIFF");
  bytes.setUint32(4, 36 + sampleRate * 2, true);
  text(8, "WAVEfmt ");
  bytes.setUint32(16, 16, true);
  bytes.setUint16(20, 1, true);
  bytes.setUint16(22, 1, true);
  bytes.setUint32(24, sampleRate, true);
  bytes.setUint32(28, sampleRate * 2, true);
  bytes.setUint16(32, 2, true);
  bytes.setUint16(34, 16, true);
  text(36, "data");
  bytes.setUint32(40, sampleRate * 2, true);
  for (let index = 0; index < sampleRate; index++) {
    const value = Math.sin((2 * Math.PI * TONE_HZ * index) / sampleRate) * TONE_AMPLITUDE;
    bytes.setInt16(44 + index * 2, Math.round(value * 32_767), true);
  }
  return new Blob([bytes.buffer], { type: "audio/wav" });
}

/** Starts page audio. Call inside the user's tap so WebKit allows playback. */
export function startPageAudio(kind: "web" | "web-playback" | "element"): PageAudio | null {
  const session = (navigator as unknown as { audioSession?: { type: string } }).audioSession;
  if (kind === "web-playback" && session) session.type = "playback";
  const audioSessionType = session?.type ?? null;
  if (kind === "element") {
    const element = new Audio(URL.createObjectURL(toneWav()));
    element.loop = true;
    void element.play().catch(() => {});
    return {
      kind,
      audioSessionType,
      state: () => (element.paused ? "paused" : "playing"),
      stop: () => {
        element.pause();
        element.removeAttribute("src");
        element.load();
      },
      states: {},
    };
  }
  const Context =
    window.AudioContext ??
    (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
  if (!Context) return null;
  const context = new Context();
  let stopped = false;
  // Resume whenever WebKit suspends or interrupts the context, as long as the work runs.
  context.addEventListener("statechange", () => {
    if (!stopped && context.state !== "running") void context.resume().catch(() => {});
  });
  const buffer = context.createBuffer(1, context.sampleRate, context.sampleRate);
  const samples = buffer.getChannelData(0);
  for (let index = 0; index < samples.length; index++)
    samples[index] = Math.sin((2 * Math.PI * TONE_HZ * index) / context.sampleRate) * TONE_AMPLITUDE;
  const source = context.createBufferSource();
  source.buffer = buffer;
  source.loop = true;
  source.connect(context.destination);
  source.start();
  void context.resume().catch(() => {});
  return {
    kind,
    audioSessionType,
    state: () => context.state,
    stop: () => {
      stopped = true;
      try {
        source.stop();
      } catch {
        /* Already stopped. */
      }
      source.disconnect();
      void context.close().catch(() => {});
    },
    states: {},
  };
}

/** Measures whether the page, the app process and a native stream keep running in the background. */
export async function keepAliveContract(
  arm: KeepAliveArm,
  options: KeepAliveOptions,
  pageAudio: PageAudio | null,
  status: (text: string) => void,
) {
  const native = await invoke<{ port: number }>("ios_bench_keepalive_start", {
    seconds: STREAM_SECONDS,
  });
  let leaseId: string | null = null;
  let mode = "unavailable";
  let characters = 0;
  const lease = await beginIOSGeneration(undefined, {
    enabled: () => true,
    begin: async () => {
      const result = await invoke<{ id: string | null; mode: string }>("plugin:ios-native|begin", {
        continued: options.continued,
        keepAliveAudio: options.keepAliveAudio,
        liveActivity: options.liveActivity,
      });
      leaseId = result.id;
      mode = result.mode;
      return result;
    },
    end: (id, success) => invoke("plugin:ios-native|end", { id, success }),
    state: getIOSNativeState,
    events: window,
  });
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

  const stream = {
    chunks: 0,
    hiddenChunks: 0,
    maxGapMs: 0,
    longGaps: [] as [number, number][],
    done: false,
    error: null as string | null,
  };
  const streamTask = (async () => {
    try {
      const response = await fetchTauriHttpStream({
        url: `http://127.0.0.1:${native.port}/`,
        method: "GET",
        headers: {},
        idleTimeoutMs: 0,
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
    } catch (error) {
      stream.error = error instanceof Error ? error.name : "error";
    }
  })();

  const ticks = { total: 0, hidden: 0, maxGapMs: 0, longGaps: [] as [number, number][] };
  const samples: unknown[] = [];
  let progressErrors = 0;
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
    if (pageAudio) {
      const state = (document.hidden ? "hidden-" : "visible-") + pageAudio.state();
      pageAudio.states[state] = (pageAudio.states[state] ?? 0) + 1;
    }
    if (ticks.total % 8 === 0 && leaseId) {
      const stage = since() < 10_000 ? 1 : since() < 20_000 ? 2 : 3;
      await invoke("plugin:ios-native|generation_progress", {
        id: leaseId,
        completed: stage,
        count: characters,
      }).catch(() => progressErrors++);
    }
    if (ticks.total % 60 === 0) {
      const state = await getIOSNativeState().catch(() => null);
      samples.push({ at: since(), hidden: document.hidden, state, pageAudio: pageAudio?.state() ?? null });
    }
    // Finish a few seconds after the test brings the app back.
    if (visibleAgainAt !== null && since() - visibleAgainAt > 3_000) break;
  }
  document.removeEventListener("visibilitychange", onVisibility);
  const beforeEnd = await getIOSNativeState();
  const expired = lease.expired();
  await lease.dispose(true);
  pageAudio?.stop();
  const nativeTicks = await invoke("ios_bench_keepalive_take");
  await Promise.race([streamTask, pause(1_000)]);
  return {
    arm,
    mode,
    hiddenAt,
    visibleAgainAt,
    expired,
    js: ticks,
    native: nativeTicks,
    stream,
    characters,
    progressErrors,
    options,
    pageAudio: pageAudio
      ? { kind: pageAudio.kind, audioSessionType: pageAudio.audioSessionType, states: pageAudio.states }
      : null,
    initialState,
    samples,
    beforeEnd,
    finalState: await getIOSNativeState(),
  };
}
