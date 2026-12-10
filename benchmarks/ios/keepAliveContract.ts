import { invoke } from "@tauri-apps/api/core";
import { beginIOSGeneration, getIOSNativeState } from "../../src/ts/iosNative";
import { fetchTauriHttpStream } from "../../src/ts/network/tauriHttpStream";

export type KeepAliveArm = "none" | "native" | "native-web";

interface PageAudio {
  context: AudioContext;
  source: AudioBufferSourceNode;
  states: Record<string, number>;
}

const pause = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
const STREAM_SECONDS = 240;
const HARD_LIMIT_MS = 300_000;

/** A 20 Hz tone far below hearing. Call inside the user's tap so WebKit starts the context. */
export function startPageAudio(): PageAudio | null {
  const Context =
    window.AudioContext ??
    (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
  if (!Context) return null;
  const context = new Context();
  const buffer = context.createBuffer(1, context.sampleRate, context.sampleRate);
  const samples = buffer.getChannelData(0);
  for (let index = 0; index < samples.length; index++)
    samples[index] = Math.sin((2 * Math.PI * 20 * index) / context.sampleRate) * 0.002;
  const source = context.createBufferSource();
  source.buffer = buffer;
  source.loop = true;
  source.connect(context.destination);
  source.start();
  void context.resume().catch(() => {});
  return { context, source, states: {} };
}

function stopPageAudio(audio: PageAudio | null) {
  if (!audio) return;
  try {
    audio.source.stop();
  } catch {
    /* Already stopped. */
  }
  audio.source.disconnect();
  void audio.context.close().catch(() => {});
}

/** Measures whether the page, the app process and a native stream keep running in the background. */
export async function keepAliveContract(
  arm: KeepAliveArm,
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
        continued: true,
        keepAliveAudio: arm !== "none",
        liveActivity: true,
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
    if (pageAudio) pageAudio.states[pageAudio.context.state] = (pageAudio.states[pageAudio.context.state] ?? 0) + 1;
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
      samples.push({ at: since(), hidden: document.hidden, state, pageAudio: pageAudio?.context.state ?? null });
    }
    // Finish a few seconds after the test brings the app back.
    if (visibleAgainAt !== null && since() - visibleAgainAt > 3_000) break;
  }
  document.removeEventListener("visibilitychange", onVisibility);
  const beforeEnd = await getIOSNativeState();
  const expired = lease.expired();
  await lease.dispose(true);
  stopPageAudio(pageAudio);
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
    pageAudio: pageAudio ? { states: pageAudio.states } : null,
    initialState,
    samples,
    beforeEnd,
    finalState: await getIOSNativeState(),
  };
}
