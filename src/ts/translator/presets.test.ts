import { readFileSync } from "node:fs";
import { beforeEach, describe, expect, it, vi } from "vitest";

// Load the utility re-exports without initializing the WebView.
vi.mock("src/ts/util", () => import("../bufferCrypto"));

import {
    createTranslatorPreset,
    decodeTranslatorPresetFile,
    encodeTranslatorPresetFile,
    getCurrentTranslatorPresetFromState,
    getTranslatorPresetDownloadName,
    normalizeImportedTranslatorPreset,
    normalizeTranslatorPresetState,
    translatorPresetImportExtensions,
    type TranslatorPresetStateLike,
} from "./presets";

describe("normalizeTranslatorPresetState", () => {
    it("creates a default preset from legacy translator settings", () => {
        const state: TranslatorPresetStateLike = {
            translatorPrompt: "Translate to {{slot}}.",
            translatorMaxResponse: 321,
        };

        normalizeTranslatorPresetState(state);

        expect(state.translatorPresets).toEqual([
            {
                name: "Default",
                prompt: "Translate to {{slot}}.",
                maxResponse: 321,
            },
        ]);
        expect(state.translatorPresetId).toBe(0);
        expect(state.translatorPrompt).toBe("Translate to {{slot}}.");
        expect(state.translatorMaxResponse).toBe(321);
    });

    it("clamps invalid preset ids and syncs legacy fields from the selected preset", () => {
        const state: TranslatorPresetStateLike = {
            translatorPrompt: "legacy",
            translatorMaxResponse: 1000,
            translatorPresets: [
                createTranslatorPreset("Fast", {
                    prompt: "Fast preset",
                    maxResponse: 128,
                }),
            ],
            translatorPresetId: 99,
        };

        normalizeTranslatorPresetState(state);

        expect(state.translatorPresetId).toBe(0);
        expect(state.translatorPrompt).toBe("Fast preset");
        expect(state.translatorMaxResponse).toBe(128);
    });
});

describe("getCurrentTranslatorPresetFromState", () => {
    it("reuses a valid selected preset without renormalizing the preset array", () => {
        const presets = [
            createTranslatorPreset("Default", {
                prompt: "Default prompt",
                maxResponse: 128,
            }),
            createTranslatorPreset("Detailed", {
                prompt: "Detailed prompt",
                maxResponse: 256,
            }),
        ];
        const state: TranslatorPresetStateLike = {
            translatorPrompt: "legacy prompt",
            translatorMaxResponse: 1000,
            translatorPresets: presets,
            translatorPresetId: 1,
        };

        const preset = getCurrentTranslatorPresetFromState(state);

        expect(preset).toBe(presets[1]);
        expect(state.translatorPresets).toBe(presets);
        expect(state.translatorPrompt).toBe("Detailed prompt");
        expect(state.translatorMaxResponse).toBe(256);
    });
});

describe("translator preset file codec", () => {
    beforeEach(() => {
        vi.stubGlobal("window", { crypto: globalThis.crypto });
        const fetchMap = vi.spyOn(globalThis, "fetch").mockImplementation(async input => {
            if (String(input).endsWith("rpack_map.bin")) {
                return new Response(readFileSync("src/ts/rpack/rpack_map.bin"));
            }
            throw new Error("Unexpected request");
        });
        return () => {
            fetchMap.mockRestore();
            vi.unstubAllGlobals();
        };
    });

    it("uses distinct default names for imported and exported blank names", async () => {
        const blank = { name: "  ", prompt: "Hello 🌍", maxResponse: 1024 };
        expect(normalizeImportedTranslatorPreset(blank)).toEqual({ ...blank, name: "Imported Preset" });
        const encoded = await encodeTranslatorPresetFile(blank);
        expect(await decodeTranslatorPresetFile(encoded)).toEqual({ ...blank, name: "Preset" });
    });

    it("only allows .risutl files in the import picker", () => {
        expect(translatorPresetImportExtensions).toEqual(["risutl"]);
    });

    it("round-trips the new encrypted .risutl file payload", async () => {
        const preset = createTranslatorPreset("My Preset", {
            prompt: "Translate into {{slot}}.",
            maxResponse: 256,
        });

        const encoded = await encodeTranslatorPresetFile(preset);
        const decoded = await decodeTranslatorPresetFile(encoded);

        expect(decoded).toEqual(preset);
        expect(() => JSON.parse(new TextDecoder().decode(encoded))).toThrow();
        expect(getTranslatorPresetDownloadName("My/Translator:Preset")).toBe(
            "translator_preset_My_Translator_Preset.risutl"
        );
    });

    it("rejects plain JSON translator preset payloads", async () => {
        const plainJsonPayload = new TextEncoder().encode(
            JSON.stringify({
                type: "risu",
                ver: 1,
                data: {
                    name: "Plain JSON Preset",
                    prompt: "Plain JSON prompt",
                    maxResponse: 111,
                },
            })
        );

        await expect(decodeTranslatorPresetFile(plainJsonPayload)).rejects.toThrow(
            "Invalid translator preset file."
        );
    });

    it("rejects non-translator preset payloads", async () => {
        const hypaLikePayload = new TextEncoder().encode(
            JSON.stringify({
                type: "risu",
                ver: 1,
                data: {
                    name: "HypaV3",
                    settings: {
                        summarizationPrompt: "not a translator preset",
                    },
                },
            })
        );

        await expect(decodeTranslatorPresetFile(hypaLikePayload)).rejects.toThrow(
            "Invalid translator preset file."
        );
    });
});
