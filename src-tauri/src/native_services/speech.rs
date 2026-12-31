//! Speech and voice lists share the translation session and the same page lifetime.
//! The WebView supplies the live settings after its hooks and takes the audio as raw bytes.

use super::{
    assets::read_asset, http::NativeHttp, raw_frame, translation::{TranslationState, WireCache, WireSettings},
    Caps, Driver, Driven, Kept, NeedServer, Policy, Pool, RawUnavailable, ServiceResponse, WireReply, WireText, UNSERVED,
};
use risunest_ir::{budget::Charge, json, Budget, Text, Value};
use risunest_services::{
    exchange::{Machine, Need, Reply, ServiceError, Step},
    speech::{Outcome, Session, Settings, Speech, VoiceList, VoiceOutcome, VoiceSettings, Voices},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// A native read can hold two audio buffers while growing. Android holds the base64 reply and
// the decoded bytes together. Leave room for both paths and the encoded reference voice. The page runs three speeches at
// once; the other sessions are for those it no longer waits for because their server does not answer. Their bytes
// together must fit a 32-bit `usize`.
const CAPS: Caps = Caps {
    sessions: 5,
    session_bytes: 704 << 20,
    response_bytes: 256 << 20,
};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum List { Elevenlab, Voicevox, Novelai, Openai, Fishspeech, Webspeech }

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum SpeechRequest {
    Say {
        settings: WireText,
        text: WireText,
        translated: Option<WireText>,
        http_error: WireText,
        translation: WireSettings,
        cache: WireCache,
    },
    Voices { settings: WireText, list: List },
}

enum Call {
    Say(Box<Speech>),
    Voices(VoiceList),
}

impl SpeechRequest {
    fn build(self, budget: &Budget) -> Result<Call, ServiceError> {
        let settings = match &self {
            Self::Say { settings, .. } | Self::Voices { settings, .. } => settings,
        };
        let mut values = json::parse_json_text(&settings.text(budget)?, budget)?;
        let mut field = |name: &str| -> Result<Value, risunest_ir::Error> {
            Ok(values.take(name.as_bytes(), budget)?.unwrap_or(Value::Undefined))
        };
        let voices = VoiceSettings {
            eleven_labs_key: field("elevenLabKey")?,
            voicevox_url: field("voicevoxUrl")?,
            fish_speech_key: field("fishSpeechKey")?,
        };
        match self {
            Self::Say { text, translated, http_error, translation, cache, .. } => {
                let settings = Settings {
                    mode: field("ttsMode")?,
                    speech: field("ttsSpeech")?,
                    voicevox: field("voicevoxConfig")?,
                    openai: field("oaiTTSConfig")?,
                    openai_voice: field("oaiVoice")?,
                    novelai: field("naittsConfig")?,
                    huggingface: field("hfTTS")?,
                    gpt_sovits: field("gptSoVitsConfig")?,
                    fish_speech: field("fishSpeechConfig")?,
                    eleven_labs_key: voices.eleven_labs_key,
                    voicevox_url: voices.voicevox_url,
                    openai_key: field("openAIKey")?,
                    novelai_key: field("NAIApiKey")?,
                    huggingface_key: field("huggingfaceKey")?,
                    fish_speech_key: voices.fish_speech_key,
                    http_error: http_error.text(budget)?,
                    translation: translation.settings(budget)?,
                };
                let mut speech = Speech::new(settings, &text.text(budget)?, budget)?.record_translations(cache.capacity());
                if let Some(translated) = translated {
                    speech = speech.with_translation(&translated.text(budget)?, budget)?;
                }
                Ok(Call::Say(Box::new(speech)))
            }
            Self::Voices { list, .. } => {
                let list = match list {
                    List::Elevenlab => Voices::ElevenLabs,
                    List::Voicevox => Voices::Voicevox,
                    List::Novelai => Voices::NovelAi,
                    List::Openai => Voices::OpenAi,
                    List::Fishspeech => Voices::FishSpeech,
                    List::Webspeech => Voices::WebSpeech,
                };
                Ok(Call::Voices(VoiceList::new(list, voices)))
            }
        }
    }
}

#[derive(Debug)]
enum Output {
    Say(Outcome),
    List(WireOutcome),
}

fn speech_step(step: Step<Outcome>) -> Step<Output> {
    match step {
        Step::Need(need) => Step::Need(need),
        Step::Done(output) => Step::Done(Output::Say(output)),
    }
}

fn list_step(step: Step<VoiceOutcome>, budget: &Budget) -> Result<Step<Output>, ServiceError> {
    let result = match step {
        Step::Need(need) => return Ok(Step::Need(need)),
        Step::Done(VoiceOutcome::Threw(error)) => WireOutcome::Threw { threw: WireText::of(&error) },
        Step::Done(VoiceOutcome::Returned(value)) => WireOutcome::Returned {
            returned: json::stringify(&value, budget)?.as_ref().map(WireText::of),
        },
    };
    Ok(Step::Done(Output::List(result)))
}

impl Machine for Call {
    type Context = Session;
    type Output = Output;

    fn start(&mut self, context: &mut Session, budget: &Budget) -> Result<Step<Output>, ServiceError> {
        match self {
            Self::Say(call) => call.start(context, budget).map(speech_step),
            Self::Voices(call) => list_step(call.start(&mut (), budget)?, budget),
        }
    }

    fn resume(&mut self, context: &mut Session, reply: Reply, budget: &Budget) -> Result<Step<Output>, ServiceError> {
        match self {
            Self::Say(call) => call.resume(context, reply, budget).map(speech_step),
            Self::Voices(call) => list_step(call.resume(&mut (), reply, budget)?, budget),
        }
    }
}

struct References<R: tauri::Runtime>(tauri::AppHandle<R>);

impl<R: tauri::Runtime> NeedServer for References<R> {
    fn serve(&self, need: Need, budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError> {
        let Need::ReadAsset(asset) = need else { return Err(ServiceError::Protocol(UNSERVED)) };
        budget.check()?;
        let key = String::from_utf16_lossy(&asset.0.units().collect::<Vec<_>>());
        let available = budget.limits().max_owned_bytes.saturating_sub(budget.owned_bytes());
        match read_asset(&self.0, &key, available as u64, budget) {
            Ok(bytes) => {
                let held = budget.reserve_owned(bytes.len())?;
                Ok((Reply::Asset(bytes), Some(held)))
            }
            Err(error) => Ok((Reply::Failed { error: Text::from_str(&error, budget)? }, None)),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Playback {
    audio: Kept,
    mime: WireText,
    gain: Option<serde_json::Value>,
    failure_prefix: WireText,
}

#[derive(Debug, Serialize)]
pub struct TranslationPair {
    text: WireText,
    result: WireText,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum WireOutcome {
    Say { alerts: Vec<WireText>, playback: Option<Playback>, translations: Vec<TranslationPair> },
    Returned { returned: Option<WireText> },
    Threw { threw: WireText },
}

type SpeechResponse = ServiceResponse<WireOutcome>;

fn response(driven: Driven<Output>) -> SpeechResponse {
    driven.respond_kept(|output, kept| match output {
        Output::List(result) => result,
        Output::Say(result) => WireOutcome::Say {
            alerts: result.alerts.iter().map(WireText::of).collect(),
            translations: result.translations.iter().map(|(source, target)| TranslationPair {
                text: WireText::of(source), result: WireText::of(target),
            }).collect(),
            playback: result.playback.zip(kept).map(|(playback, audio)| Playback {
                audio,
                mime: WireText::of(&playback.mime),
                gain: playback.gain.map(|gain| if gain.is_finite() { gain.into() } else { "nonfinite".into() }),
                failure_prefix: WireText::of(&playback.failure_prefix),
            }),
        },
    })
}

pub struct SpeechState {
    driver: Driver<Call>,
}

impl SpeechState {
    pub(crate) fn new<R: tauri::Runtime>(app: &tauri::AppHandle<R>, translation: &TranslationState) -> Self {
        Self::with(translation, NativeHttp::default(), Arc::new(References(app.clone())), CAPS)
    }

    fn with(translation: &TranslationState, http: NativeHttp, server: Arc<dyn NeedServer>, caps: Caps) -> Self {
        let driver = Driver::<Call>::over(translation.context(), http, caps, Pool::new(caps.sessions * caps.session_bytes))
            .with_policy(Policy::PER_NEED)
            .serving(server)
            .replying_raw()
            .keeping(|output| match output {
                Output::Say(result) => result.playback.as_mut().map(|playback| std::mem::take(&mut playback.audio)),
                Output::List(_) => None,
            });
        Self { driver }
    }

    async fn start(&self, translation: &TranslationState, request: SpeechRequest) -> SpeechResponse {
        if let SpeechRequest::Say { cache, .. } = &request {
            translation.prepare_cache(cache);
        }
        response(self.driver.start(move |budget| request.build(budget)).await)
    }
}

#[tauri::command]
pub async fn speech_start(
    state: tauri::State<'_, SpeechState>,
    translation: tauri::State<'_, TranslationState>,
    request: SpeechRequest,
) -> Result<SpeechResponse, String> { let _command = risunest_ir::wait_span!("cmd:speech_start");
    Ok(Box::pin(state.start(&translation, request)).await.logged("speech_start"))
}

#[tauri::command]
pub async fn speech_resume(state: tauri::State<'_, SpeechState>, session: u32, reply: WireReply) -> Result<SpeechResponse, String> { let _command = risunest_ir::wait_span!("cmd:speech_resume");
    Ok(response(Box::pin(state.driver.resume(session, reply)).await).logged("speech_resume"))
}

#[tauri::command]
pub async fn speech_resume_raw(state: tauri::State<'_, SpeechState>, request: tauri::ipc::Request<'_>) -> Result<SpeechResponse, RawUnavailable> { let _command = risunest_ir::wait_span!("cmd:speech_resume_raw");
    let frame = raw_frame(request.body())?;
    Ok(response(Box::pin(state.driver.resume_raw(frame)).await).logged("speech_resume_raw"))
}

#[tauri::command]
pub async fn speech_take(state: tauri::State<'_, SpeechState>, session: u32) -> Result<tauri::ipc::Response, String> { let _command = risunest_ir::wait_span!("cmd:speech_take");
    state.driver.take(session).map(tauri::ipc::Response::new).ok_or_else(|| "services-session".to_owned())
}

#[tauri::command]
pub async fn speech_cancel(state: tauri::State<'_, SpeechState>, session: u32) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:speech_cancel");
    state.driver.cancel(session);
    Ok(())
}

#[cfg(test)]
#[path = "speech_tests.rs"]
mod tests;
