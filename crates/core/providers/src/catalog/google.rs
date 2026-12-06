use super::{Entry, Provider};
use risunest_ir::provider::{LlmFlag, LlmFlag::*, LlmFormat};

const SAMPLING: &[&str] = &["temperature", "top_k", "top_p", "presence_penalty", "frequency_penalty"];
const THINKING_BUDGET: &[&str] = &["thinking_tokens", "temperature", "top_k", "top_p", "presence_penalty", "frequency_penalty"];
const FLASH_3: &[LlmFlag] = &[HasImageInput, PoolSupported, HasAudioInput, HasVideoInput, HasStreaming, RequiresAlternateRole,
    GeminiThinking, HasFirstSystemPrompt];
const FLASH_25_OFF: &[LlmFlag] = &[GeminiBlockOff, HasImageInput, PoolSupported, HasAudioInput, HasVideoInput, HasStreaming,
    RequiresAlternateRole, GeminiThinking, HasFirstSystemPrompt];
const FLASH_20: &[LlmFlag] = &[GeminiBlockOff, HasImageInput, HasFirstSystemPrompt, PoolSupported, HasAudioInput, HasVideoInput,
    HasStreaming, RequiresAlternateRole];
const FLASH_15: &[LlmFlag] = &[HasImageInput, HasFirstSystemPrompt, HasStreaming, RequiresAlternateRole];

const fn flash(id: &'static str, name: &'static str, flags: &'static [LlmFlag], parameters: &'static [&'static str]) -> Entry {
    Entry { id, name, internal_id: None, short_name: None, tokenizer: 10, provider: Provider::GoogleCloud,
        format: LlmFormat::GoogleCloud, flags, parameters, key_identifier: None }
}

const fn latest(id: &'static str, name: &'static str) -> Entry {
    flash(id, name, &[HasImageInput, PoolSupported, HasAudioInput, HasVideoInput, HasStreaming, RequiresAlternateRole,
        GeminiThinking, GeminiThinkingNoMinimal, HasFirstSystemPrompt], &["reasoning_effort"])
}

const fn flash_three(id: &'static str, name: &'static str) -> Entry {
    flash(id, name, FLASH_3, &["reasoning_effort", "temperature", "top_k", "top_p"])
}

/// Text Flash and Flash Lite rows in `src/ts/model/providers/google.ts`.
pub(super) const FLASH: &[Entry] = &[
    latest("gemini-flash-latest", "Gemini Flash Latest"),
    latest("gemini-flash-lite-latest", "Gemini Flash Lite Latest"),
    latest("gemini-3.8-flash", "Gemini Flash 3.8"),
    latest("gemini-3.7-flash", "Gemini Flash 3.7"),
    flash_three("gemini-3.6-flash", "Gemini Flash 3.6"),
    flash_three("gemini-3.5-flash", "Gemini Flash 3.5"),
    flash_three("gemini-3.5-flash-lite", "Gemini Flash Lite 3.5"),
    flash("gemini-3-flash-preview", "Gemini Flash 3 Preview", FLASH_3,
        &["reasoning_effort", "temperature", "top_k", "top_p", "presence_penalty", "frequency_penalty"]),
    flash("gemini-2.5-flash-lite-preview-09-2025", "Gemini Flash Lite 2.5 Preview (09/25)", FLASH_25_OFF, THINKING_BUDGET),
    flash("gemini-2.5-flash-preview-09-2025", "Gemini Flash 2.5 Preview (09/25)", FLASH_25_OFF, THINKING_BUDGET),
    flash("gemini-2.5-flash-lite-preview-06-17", "Gemini Flash Lite 2.5 preview (06/17)", FLASH_25_OFF, THINKING_BUDGET),
    flash("gemini-2.5-flash-preview-05-20", "Gemini Flash 2.5 Preview (05/20)", FLASH_25_OFF, THINKING_BUDGET),
    flash("gemini-2.5-flash-preview-04-17", "Gemini Flash 2.5 Preview (04/17)", FLASH_25_OFF, THINKING_BUDGET),
    flash("gemini-2.5-flash", "Gemini Flash 2.5", FLASH_3, THINKING_BUDGET),
    flash("gemini-2.5-flash-lite", "Gemini Flash Lite 2.5", FLASH_25_OFF, THINKING_BUDGET),
    flash("gemini-2.0-flash-lite-preview-02-05", "Gemini Flash Lite Preview 2.0 0205",
        &[GeminiBlockOff, HasImageInput, HasFirstSystemPrompt, PoolSupported, HasAudioInput, HasVideoInput, HasStreaming,
            RequiresAlternateRole, NoCivilIntegrity], SAMPLING),
    flash("gemini-2.0-flash", "Gemini Flash 2.0", FLASH_20, SAMPLING),
    flash("gemini-2.0-flash-001", "Gemini Flash 2.0 001", FLASH_20, SAMPLING),
    flash("gemini-2.0-flash-lite", "Gemini Flash Lite 2.0", FLASH_20, SAMPLING),
    flash("gemini-2.0-flash-lite-001", "Gemini Flash Lite 2.0 001", FLASH_20, SAMPLING),
    flash("gemini-1.5-flash-002", "Gemini Flash 1.5 002", FLASH_15, &["temperature", "top_k", "top_p"]),
    flash("gemini-1.5-flash", "Gemini Flash 1.5", FLASH_15, &["temperature", "top_k", "top_p"]),
];
