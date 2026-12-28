import { configurePluginStartup, pluginStartupState } from 'src/ts/plugins/pluginStartupGate'
import { language } from 'src/lang'
import { afterEach, beforeEach, expect, it, onTestFinished, vi } from "vitest";
import { globalFetch } from "src/ts/globalApi.svelte";
import { getModelInfo, LLMFormat, LLMProvider } from "src/ts/model/modellist";
import { getGenerationModelString } from "../models/modelString";
import { getTools } from "../mcp/mcp";
import { risuUnescape } from "src/ts/parser/parser.svelte";
import { getCurrentCharacter, type character } from "src/ts/storage/database.svelte";
import { runTrigger } from "../triggers";
import { isTruncatedFinishReason, requestChatData, requestChatDataMain } from "./request";

const mocks = vi.hoisted(() => ({
  fetch: vi.fn(),
  db: {
    aiModel: "ollama-cloud",
    ollamaRequestFormat: 15,
    ollamaCloudModel: "synthetic-cloud:latest",
    ollamaCloudModelName: "Synthetic Cloud",
    ollamaModel: "synthetic-local",
    ollamaModelName: "Synthetic Local",
    ollamaURL: "http://local-model.invalid",
    ollamaThinkingMode: "high",
    ollamaApiKey: "synthetic-key",
    useStreaming: true,
    temperature: 70,
    genTime: 1,
  },
}));
const syntheticCloudModel = mocks.db.ollamaCloudModel;
const syntheticCloudDisplay = mocks.db.ollamaCloudModelName;
vi.mock("src/ts/globalApi.svelte", () => ({
  fetchNative: mocks.fetch,
  globalFetch: vi.fn(),
}));
vi.mock("src/ts/storage/database.svelte", () => ({
  getDatabase: () => mocks.db,
  getCurrentCharacter: vi.fn(),
  getCurrentChat: vi.fn(),
}));
vi.mock("src/ts/stores.svelte", () => ({ DBState: { db: mocks.db } }));
vi.mock("src/ts/plugins/apiV3/v3.svelte", () => ({ customV3ProviderMetaStore: [] }));
vi.mock("src/ts/parser/parser.svelte", async () => (await import('src/ts/parser/parser.testSupport')).parserStubModule({
  risuChatParser: vi.fn(),
  risuEscape: vi.fn(),
  risuUnescape: vi.fn(),
}));
vi.mock("src/ts/plugins/plugins.svelte", async () => ({
  customProviderStore: (await import("svelte/store")).writable([]),
  pluginProcess: vi.fn(),
  pluginV2: { replacerbeforeRequest: new Set(), replacerafterRequest: new Set() },
}));
vi.mock("src/ts/tokenizer", () => ({ tokenizeNum: vi.fn() }));
vi.mock("src/ts/util", () => ({ sleep: vi.fn(), getUserName: () => "Synthetic User" }));
vi.mock("../mcp/mcp", () => ({ getTools: vi.fn() }));
vi.mock("../models/nai", () => ({
  NovelAIBadWordIds: [],
  stringlizeNAIChat: vi.fn(),
}));
vi.mock("../prompt", () => ({ OobaParams: [] }));
vi.mock("../templates/chatTemplate", () => ({ applyChatTemplate: vi.fn() }));
vi.mock("../transformers", () => ({ runTransformers: vi.fn() }));
vi.mock("../triggers", () => ({ runTrigger: vi.fn() }));
vi.mock("./anthropic", () => ({ requestClaude: vi.fn() }));
vi.mock("./google", () => ({ requestGoogleCloudVertex: vi.fn() }));
vi.mock("./openAI/requests", () => ({
  requestOpenAI: vi.fn(),
  requestOpenAILegacyInstruct: vi.fn(),
  requestOpenAIResponseAPI: vi.fn(),
}));
beforeEach(() => {
  vi.clearAllMocks();
  mocks.db.ollamaRequestFormat = LLMFormat.Ollama;
  vi.stubEnv("OLLAMA_API_KEY", "synthetic-sdk-key");
});
afterEach(() => {
  vi.unstubAllEnvs();
});

function expectCloudRequest(body: object) {
  expect(mocks.fetch).toHaveBeenCalledOnce();
  const [url, request] = mocks.fetch.mock.calls[0];
  expect(new URL(url).href).toBe("https://ollama.com/api/chat");
  expect(request).toMatchObject({ method: "POST", interceptor: "ollama_sdk" });
  const headers = new Headers(request.headers);
  expect(headers.get("authorization")).toBe("Bearer synthetic-key");
  expect(headers.get("content-type")).toBe("application/json");
  expect(headers.get("accept")).toBe("application/json");
  expect(JSON.parse(request.body)).toEqual({ model: syntheticCloudModel, think: "high", ...body });
}

it.each(["caller", "consumer"])(
  "propagates %s cancellation through the Ollama SDK to native HTTP",
  async (kind) => {
    let source!: ReadableStreamDefaultController<Uint8Array>;
    let transportSignal!: AbortSignal;
    const encoder = new TextEncoder();
    const line = (done: boolean) =>
      encoder.encode(
        JSON.stringify({
          message: { role: "assistant", content: "합성🐿️" },
          done,
        }) + "\n",
      );
    mocks.fetch.mockImplementation(async (_url, options) => {
      transportSignal = options.signal;
      return new Response(
        new ReadableStream<Uint8Array>({
          start(controller) {
            source = controller;
            controller.enqueue(line(false));
            transportSignal.addEventListener(
              "abort",
              () => controller.error(new DOMException("Stopped", "AbortError")),
              { once: true },
            );
          },
        }),
        { headers: { "Content-Type": "application/x-ndjson" } },
      );
    });
    const caller = new AbortController();
    const response = await requestChatDataMain(
      {
        formated: [{ role: "user", content: "synthetic" }],
        bias: {},
        useStreaming: true,
      },
      "model",
      caller.signal,
    );
    expect(response.type).toBe("streaming");
    if (response.type !== "streaming")
      throw Error("Expected streaming response");
    const reader = response.result.getReader();
    expect((await reader.read()).value).toEqual({ "0": "합성🐿️" });
    if (kind === "caller") caller.abort();
    else await reader.cancel();
    try {
      expect(transportSignal.aborted).toBe(true);
    } finally {
      if (!transportSignal.aborted) {
        source.enqueue(line(true));
        source.close();
      }
      await reader.cancel().catch(() => undefined);
    }
  },
);

it("streams adjacent Cloud JSON objects across UTF-8 and escape splits and releases at EOF", async () => {
  let transportSignal!: AbortSignal;
  const fragment = '합성🐿️ {"quote": "\\path"}';
  const encodeFrame = (content: string, thinking: string, done: boolean) =>
    JSON.stringify({ message: { role: "assistant", content, thinking }, done });
  const bytes = new TextEncoder().encode(
    encodeFrame(fragment, "first ", false) + encodeFrame(" tail", "second", true),
  );
  const splitUtf8 = bytes.indexOf(0xf0) + 2;
  const splitEscape = bytes.findIndex((byte, index) => byte === 0x5c && bytes[index + 1] === 0x22) + 1;
  mocks.fetch.mockImplementation(async (_url, options) => {
    transportSignal = options.signal;
    return new Response(
      new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(bytes.subarray(0, splitUtf8));
          controller.enqueue(bytes.subarray(splitUtf8, splitEscape));
          controller.enqueue(bytes.subarray(splitEscape));
          controller.close();
        },
      }),
      { headers: { "Content-Type": "application/x-ndjson" } },
    );
  });
  const response = await requestChatDataMain(
    {
      formated: [{ role: "user", content: "synthetic" }],
      bias: {},
      useStreaming: true,
    },
    "model",
    new AbortController().signal,
  );
  if (response.type !== "streaming")
    throw Error("Expected streaming response");
  expect(response.model).toBe("ollama-cloud");
  expectCloudRequest({ stream: true, messages: [{ role: "user", content: "synthetic" }] });
  const reader = response.result.getReader();
  expect((await reader.read()).value).toEqual({ "0": `<Thoughts>\nfirst \n</Thoughts>\n\n${fragment}` });
  expect((await reader.read()).value).toEqual({ "0": `<Thoughts>\nfirst second\n</Thoughts>\n\n${fragment} tail` });
  expect(await reader.read()).toEqual({ done: true, value: undefined });
  expect(transportSignal.aborted).toBe(true);
});

it("propagates a body error mid-stream and releases the native request", async () => {
  let transportSignal!: AbortSignal;
  let source!: ReadableStreamDefaultController<Uint8Array>;
  mocks.fetch.mockImplementation(async (_url, options) => {
    transportSignal = options.signal;
    return new Response(
      new ReadableStream<Uint8Array>({
        start(controller) {
          source = controller;
          controller.enqueue(
            new TextEncoder().encode(
              JSON.stringify({
                message: { role: "assistant", content: "합성" },
                done: false,
              }) + "\n",
            ),
          );
        },
      }),
      { headers: { "Content-Type": "application/x-ndjson" } },
    );
  });
  const response = await requestChatDataMain(
    {
      formated: [{ role: "user", content: "synthetic" }],
      bias: {},
      useStreaming: true,
    },
    "model",
    new AbortController().signal,
  );
  if (response.type !== "streaming")
    throw Error("Expected streaming response");
  const reader = response.result.getReader();
  expect((await reader.read()).value).toEqual({ "0": "합성" });
  source.error(new TypeError("synthetic network failure"));
  await expect(reader.read()).rejects.toThrow("synthetic network failure");
  expect(transportSignal.aborted).toBe(true);
});

it("cancels while the Ollama request is still waiting for response headers", async () => {
  let transportSignal!: AbortSignal;
  mocks.fetch.mockImplementation((_url, options) => {
    transportSignal = options.signal;
    return new Promise((_resolve, reject) =>
      transportSignal.addEventListener(
        "abort",
        () => reject(new DOMException("Stopped", "AbortError")),
        { once: true },
      ),
    );
  });
  const caller = new AbortController();
  const pending = requestChatDataMain(
    {
      formated: [{ role: "user", content: "synthetic" }],
      bias: {},
      useStreaming: true,
    },
    "model",
    caller.signal,
  );
  const rejected = expect(pending).rejects.toMatchObject({
    name: "AbortError",
  });
  await vi.waitFor(() => expect(mocks.fetch).toHaveBeenCalledOnce());
  caller.abort();
  await rejected;
  expect(transportSignal.aborted).toBe(true);
});

it("uses the Cloud catalog, wire model and stored response label for an ordinary buffered request", async () => {
  let transportSignal!: AbortSignal;
  mocks.fetch.mockImplementation(async (_url, options) => {
    transportSignal = options.signal;
    return Response.json({
      message: {
        role: "assistant",
        content: "합성🐿️",
        thinking: "synthetic reasoning",
      },
      done: true,
    });
  });
  const response = await requestChatDataMain(
    {
      formated: [
        { role: "system", content: "synthetic instructions" },
        { role: "assistant", content: "synthetic previous reply" },
        { role: "function", content: "excluded synthetic role" },
        { role: "user", content: "synthetic prompt", name: "synthetic-name" },
      ],
      bias: {},
      useStreaming: false,
    },
    "model",
    new AbortController().signal,
  );
  expect(response).toEqual({
    type: "success",
    result: "<Thoughts>\nsynthetic reasoning\n</Thoughts>\n\n합성🐿️",
    model: "ollama-cloud",
  });
  expectCloudRequest({
    stream: false,
    messages: [
      { role: "system", content: "synthetic instructions" },
      { role: "assistant", content: "synthetic previous reply" },
      { role: "user", content: "synthetic prompt" },
    ],
  });
  expect(getModelInfo("ollama-cloud")).toMatchObject({
    id: "ollama-cloud", internalID: "ollama-cloud",
    name: "Cloud", shortName: "Cloud", fullName: "Ollama Cloud",
    format: LLMFormat.Ollama, provider: LLMProvider.Ollama,
  });
  const model = response.type === "success" && response.model;
  if (!model) throw Error("Expected the returned Cloud model");
  expect(getGenerationModelString(model)).toBe(`Ollama Cloud ${syntheticCloudDisplay}`);
  mocks.db.ollamaCloudModelName = "";
  try {
    expect(getGenerationModelString(model)).toBe(`Ollama Cloud ${syntheticCloudModel}`);
  } finally {
    mocks.db.ollamaCloudModelName = syntheticCloudDisplay;
  }
  expect(transportSignal.aborted).toBe(true);
});


it.each(['ollama-cloud', 'plugin', 'gpt35'])('refuses %s before provider selection while plugins wait', async model => {
  const previous = mocks.db.aiModel
  mocks.db.aiModel = model
  configurePluginStartup(() => true, async () => {})
  pluginStartupState.set({ phase: 'waiting', since: Date.now() })
  try {
    await expect(requestChatDataMain({ formated: [], bias: {} }, 'model', new AbortController().signal))
      .resolves.toMatchObject({ type: 'fail', result: language.risuNest.pluginStartup.requestRefused })
    expect(mocks.fetch).not.toHaveBeenCalled()
  } finally {
    mocks.db.aiModel = previous
    pluginStartupState.set({ phase: 'released', since: 0 })
    configurePluginStartup(() => false, async () => {})
  }
})

it.each([
  ["ends at stream_end", (socket: SyntheticSocket) => socket.message({ event: "stream_end" }), undefined],
  ["fails when the socket closes early", (socket: SyntheticSocket) => socket.onclose?.({ code: 1006 }), "WebSocket"],
])("streams the whole Mancer reply and %s", async (_name, finish, failure) => {
  Object.assign(mocks.db, {
    aiModel: "mancer",
    textgenWebUIStreamURL: "wss://mancer.invalid/api/",
    textgenWebUIBlockingURL: "https://mancer.invalid/api/",
    ooba: { formating: {} },
  });
  let socket!: SyntheticSocket;
  const originalSocket = globalThis.WebSocket;
  globalThis.WebSocket = class extends SyntheticSocket {
    constructor() {
      super();
      socket = this;
      queueMicrotask(() => this.onopen?.());
    }
  } as never;
  onTestFinished(() => {
    mocks.db.aiModel = "ollama-cloud";
    globalThis.WebSocket = originalSocket;
  });

  const response = await requestChatDataMain(
    { formated: [{ role: "user", content: "synthetic" }], bias: {}, useStreaming: true },
    "model",
  );
  if (response.type !== "streaming") throw Error("Expected streaming response");
  const reader = response.result.getReader();
  socket.message({ event: "text_stream", text: "Low " });
  socket.message({ event: "text_stream", text: "tide" });
  expect((await reader.read()).value).toEqual({ "0": "Low " });
  expect((await reader.read()).value).toEqual({ "0": "Low tide" });

  const end = reader.read();
  finish(socket);
  if (failure) await expect(end).rejects.toThrow(failure);
  else await expect(end).resolves.toEqual({ done: true, value: undefined });
});

class SyntheticSocket {
  onopen?: () => void;
  onmessage?: (event: { data: string }) => void;
  onerror?: () => void;
  onclose?: (event: { code: number }) => void;
  send() {}
  close() {}
  message(value: unknown) {
    this.onmessage?.({ data: JSON.stringify(value) });
  }
}

it("ends a request that is stopped while it waits for the tool servers", async () => {
  vi.mocked(getTools).mockImplementationOnce((_dispatch, signal) =>
    new Promise((_, reject) => signal?.addEventListener("abort", () => reject(signal.reason), { once: true })));
  const caller = new AbortController();
  const response = requestChatData({ formated: [{ role: "user", content: "synthetic" }], bias: {} }, "model", caller.signal);
  setTimeout(() => caller.abort());
  await expect(response).resolves.toEqual({ type: "fail", result: "Aborted" });
  expect(mocks.fetch).not.toHaveBeenCalled();
});

it("sends the prompt as it is when the character has no triggers", async () => {
  vi.mocked(getTools).mockResolvedValueOnce([]);
  vi.mocked(getCurrentCharacter).mockReturnValue({ chaId: "synthetic" } as character);
  vi.mocked(risuUnescape).mockImplementation((text) => text);
  vi.mocked(runTrigger).mockResolvedValueOnce(null);
  const reported = vi.spyOn(console, "error").mockImplementation(() => {});
  onTestFinished(() => {
    reported.mockRestore();
    vi.mocked(getCurrentCharacter).mockReset();
    vi.mocked(risuUnescape).mockReset();
  });
  mocks.fetch.mockImplementation(async () => Response.json({ message: { role: "assistant", content: "Low tide" }, done: true }));

  const response = await requestChatData({ formated: [{ role: "user", content: "synthetic" }], bias: {}, useStreaming: false }, "model");

  expect(response).toMatchObject({ type: "success", result: "Low tide" });
  expect(JSON.parse(mocks.fetch.mock.calls[0][1].body).messages).toEqual([{ role: "user", content: "synthetic" }]);
  expect(reported).not.toHaveBeenCalled();
});

it("uses the sub model when separate models are on but none are stored", async () => {
  Object.assign(mocks.db, { seperateModelsForAxModels: true, subModel: "ollama-cloud" });
  onTestFinished(() => { Object.assign(mocks.db, { seperateModelsForAxModels: false }); });
  mocks.fetch.mockImplementation(async () => Response.json({ message: { role: "assistant", content: "Low tide" }, done: true }));

  const response = await requestChatDataMain({ formated: [{ role: "user", content: "synthetic" }], bias: {}, useStreaming: false }, "memory");

  expect(response).toMatchObject({ type: "success", result: "Low tide" });
});

it("keeps why a text completion of a local server ended", async () => {
  Object.assign(mocks.db, { aiModel: "ooba", textgenWebUIBlockingURL: "http://localhost:5000/api", reverseProxyOobaArgs: { mode: "instruct" } });
  onTestFinished(() => { mocks.db.aiModel = "ollama-cloud"; });
  vi.mocked(globalFetch).mockResolvedValueOnce({ ok: true, data: { choices: [{ text: "Cut off", finish_reason: "length" }] }, headers: {}, status: 200 });

  const response = await requestChatDataMain({ formated: [{ role: "user", content: "synthetic" }], bias: {}, useStreaming: false }, "model");

  expect(response).toMatchObject({ type: "success", result: "Cut off", finishReason: "length" });
});

it.each([
  ["length", true],
  ["max_output_tokens", true],
  ["max_tokens", true],
  ["MAX_TOKENS", true],
  ["stop", false],
  ["content_filter", false],
  [undefined, false],
])("tells whether a reply that ended with %s was cut off by a limit", (reason, truncated) => {
  expect(isTruncatedFinishReason(reason)).toBe(truncated);
});
