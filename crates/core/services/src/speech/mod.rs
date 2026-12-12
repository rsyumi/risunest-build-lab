//! Speech: the network modes of `sayTTS` (`src/ts/process/tts.ts`) as one [`Speech`] machine per call, and the voice
//! lists the character settings read as [`VoiceList`] machines.
//!
//! The caller keeps what stays in the WebView around a call: [`prepare`] gives the text the TTS preprocessor hooks
//! receive, the hooks run, and the machine starts from the text they return. The machine ends with the messages
//! `alertError` receives and, when TypeScript plays audio, the bytes and type the postprocessor hooks and playback
//! receive ([`Playback`]). WebSpeech and VITS stay in the WebView: a machine asked for either is a protocol error
//! (`speech-webspeech`, `speech-vits`).
//!
//! VOICEVOX and Hugging Face translate through the embedded [`Translation`] machine over the family context, the
//! translation [`Session`]; its needs and replies pass through unchanged, and its declines and protocol errors end the
//! call. A caller that translated in the WebView hands the text over with [`Speech::with_translation`], and the
//! translation machine is then never started. No mode reads the clock or draws random numbers; the Hugging Face wait is
//! [`Need::Wait`].
//!
//! A stored setting that TypeScript reads as text follows the stored-value rule: a number or boolean in its `String`
//! form, an array or object as empty text, and a missing or null value as empty text where TypeScript would write
//! `undefined` or `null`. A setting TypeScript puts into a request body as stored is sent as stored. A character or
//! database field that is missing is [`Value::Undefined`] in [`Settings`].

#[cfg(test)]
mod replay;
mod voices;

pub use crate::translation::Session;
pub use voices::{VoiceList, VoiceOutcome, VoiceSettings, Voices};

use crate::exchange::{HttpNeed, HttpResponse, Machine, Need, Reply, ServiceError, Step, Transport};
use crate::js::{self, encode_uri_component, lossy, read, response_json, response_text, thrown, to_string, trim, units, utf16, Fault, Held, Js, Units};
use crate::translation::{self, fetch_url, header_value, Call, Entry, ErrorMode, FetchUrl, Translation};
use risunest_ir::budget::Charge;
use risunest_ir::chat::AssetRef;
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{json, num, Budget, Error, Text, Value};

/// The largest audio body a request accepts.
const MAX_AUDIO_BYTES: u64 = 256 << 20;
/// The largest JSON body a request accepts.
const MAX_JSON_BYTES: u64 = 16 << 20;

/// What `Buffer.from(undefined)` throws, where TypeScript decodes the `buffer` of the text `globalFetch` returns for a
/// failed request.
const BUFFER_OF_UNDEFINED: &str = "TypeError: The first argument must be one of type string, Buffer, ArrayBuffer, Array, or Array-like Object. Received type undefined";

/// The character and database fields a call reads, each as stored.
pub struct Settings {
    /// `character.ttsMode`.
    pub mode: Value,
    /// `character.ttsSpeech`: the ElevenLabs voice and the VOICEVOX speaker.
    pub speech: Value,
    /// `character.voicevoxConfig`.
    pub voicevox: Value,
    /// `character.oaiTTSConfig` and `character.oaiVoice`.
    pub openai: Value,
    pub openai_voice: Value,
    /// `character.naittsConfig`.
    pub novelai: Value,
    /// `character.hfTTS`.
    pub huggingface: Value,
    /// `character.gptSoVitsConfig`.
    pub gpt_sovits: Value,
    /// `character.fishSpeechConfig`.
    pub fish_speech: Value,
    /// `elevenLabKey`, `voicevoxUrl`, `openAIKey`, `NAIApiKey`, `huggingfaceKey` and `fishSpeechKey`.
    pub eleven_labs_key: Value,
    pub voicevox_url: Value,
    pub openai_key: Value,
    pub novelai_key: Value,
    pub huggingface_key: Value,
    pub fish_speech_key: Value,
    /// `language.errors.httpError` in the user's language.
    pub http_error: Text,
    /// What a translation reads. Its `use_plain_fetch` is also what `globalFetch` reads.
    pub translation: translation::Settings,
}

/// The audio TypeScript hands to the postprocessor hooks and then to `decodeAudioData`.
#[derive(Debug)]
pub struct Playback {
    pub audio: Vec<u8>,
    /// The type the postprocessor hooks receive.
    pub mime: Text,
    /// The value of the gain node GPT-SoVITS puts between the source and the output; `None` where TypeScript plays
    /// through `playAudio` without one.
    pub gain: Option<f64>,
    /// What precedes `String(error)` in the alert when the hooks or playback throw: `TTS Error: `, or the HTTP error
    /// text without a separator for OpenAI.
    pub failure_prefix: Text,
}

#[derive(Debug)]
pub struct Outcome {
    /// The messages `alertError` received, in order. TypeScript raises each before it plays.
    pub alerts: Vec<Text>,
    pub playback: Option<Playback>,
    /// Successful embedded translations for the caller's live cache, in request order.
    pub translations: Vec<(Text, Text)>,
}

/// The text `sayTTS` hands to the preprocessor hooks: `None` for an empty text, where it returns first; otherwise the
/// text without `*`, and, when `read_only_quoted` (`ttsReadOnlyQuoted`) is truthy, the insides of the `"…"` and `「…」`
/// runs within a line joined, or empty text when there is none.
pub fn prepare(text: &Text, read_only_quoted: &Value, budget: &Budget) -> Result<Option<Text>, ServiceError> {
    budget.work(text.len_units() + 1)?;
    if text.len_units() == 0 { return Ok(None); }
    let stripped: Units = text.units().filter(|&unit| unit != u16::from(b'*')).collect();
    let prepared = if read_only_quoted.truthy() { quoted(&stripped) } else { stripped };
    Ok(Some(js::text(&prepared, budget)?))
}

/// `text.match(/["「](.*?)["」]/g)` with each match's first and last unit removed, joined.
fn quoted(text: &[u16]) -> Units {
    let opens = |unit: u16| unit == 0x22 || unit == 0x300c;
    let closes = |unit: u16| unit == 0x22 || unit == 0x300d;
    let ends_line = |unit: u16| matches!(unit, 0x0a | 0x0d | 0x2028 | 0x2029);
    let mut joined = Vec::new();
    let mut index = 0;
    while index < text.len() {
        if opens(text[index]) {
            let close = text[index + 1..].iter().position(|&unit| closes(unit) || ends_line(unit)).map(|offset| index + 1 + offset);
            if let Some(close) = close.filter(|&close| closes(text[close])) {
                joined.extend_from_slice(&text[index + 1..close]);
                index = close + 1;
                continue;
            }
        }
        index += 1;
    }
    joined
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode { ElevenLabs, Voicevox, OpenAi, NovelAi, HuggingFace, GptSovits, FishSpeech, WebSpeech, Vits, Other }

fn mode(value: &Value) -> Mode {
    let Value::Text(text) = value else { return Mode::Other };
    match text.as_unicode() {
        Some("elevenlab") => Mode::ElevenLabs,
        Some("VOICEVOX") => Mode::Voicevox,
        Some("openai") => Mode::OpenAi,
        Some("novelai") => Mode::NovelAi,
        Some("huggingface") => Mode::HuggingFace,
        Some("gptsovits") => Mode::GptSovits,
        Some("fishspeech") => Mode::FishSpeech,
        Some("webspeech") => Mode::WebSpeech,
        Some("vits") => Mode::Vits,
        _ => Mode::Other,
    }
}

/// A stored setting read as text (see the module documentation).
fn stored(value: &Value, budget: &Budget) -> Result<Units, Fault> {
    Ok(value.stored_text(budget)?.map(|text| units(&text)).unwrap_or_default())
}

fn stored_js(value: Js<'_>, budget: &Budget) -> Result<Units, Fault> {
    match value {
        Js::Undefined => Ok(Vec::new()),
        Js::Value(value) => stored(value, budget),
        Js::Number(number) => Ok(units(&Value::Number(number).to_text(budget)?)),
        Js::Unit(unit) => Ok(vec![unit]),
    }
}

/// `Number(value)` of a value read from a response.
fn js_number(value: Js<'_>, budget: &Budget) -> Result<f64, Fault> {
    Ok(match value {
        Js::Undefined | Js::Value(Value::Undefined) => f64::NAN,
        Js::Value(Value::Null) => 0.0,
        Js::Value(Value::Bool(flag)) => if *flag { 1.0 } else { 0.0 },
        Js::Value(Value::Number(number)) => *number,
        Js::Number(number) => number,
        Js::Value(Value::Text(text)) => num::to_number(text, budget)?,
        other => num::to_number(&js::text(&to_string(other, budget)?, budget)?, budget)?,
    })
}

/// `Buffer.from(bytes).toString()` with the `buffer` package the app installs as `Buffer`: each byte that does not
/// start a valid sequence is one U+FFFD and decoding goes on at the next byte, and a byte order mark stays.
fn buffer_text(bytes: &[u8]) -> Units {
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let first = bytes[index];
        let length = if first > 0xef { 4 } else if first > 0xdf { 3 } else if first > 0xbf { 2 } else { 1 };
        let mut point = None;
        if index + length <= bytes.len() {
            let next = |offset: usize| u32::from(bytes[index + offset]);
            let continued = |count: usize| (1..count).all(|offset| next(offset) & 0xc0 == 0x80);
            let lead = u32::from(first);
            point = match length {
                1 => (first < 0x80).then_some(lead),
                2 => Some((lead & 0x1f) << 6 | (next(1) & 0x3f)).filter(|&value| continued(2) && value > 0x7f),
                3 => Some((lead & 0x0f) << 12 | (next(1) & 0x3f) << 6 | (next(2) & 0x3f))
                    .filter(|&value| continued(3) && value > 0x7ff && !(0xd800..=0xdfff).contains(&value)),
                _ => Some((lead & 0x0f) << 18 | (next(1) & 0x3f) << 12 | (next(2) & 0x3f) << 6 | (next(3) & 0x3f))
                    .filter(|&value| continued(4) && (0x10000..0x110000).contains(&value)),
            };
        }
        match point {
            None => {
                output.push(0xfffd);
                index += 1;
            }
            Some(point) => {
                if point > 0xffff {
                    let offset = point - 0x10000;
                    output.extend([0xd800 | (offset >> 10) as u16, 0xdc00 | (offset & 0x3ff) as u16]);
                } else {
                    output.push(point as u16);
                }
                index += length;
            }
        }
    }
    output
}

/// `btoa` of the bytes as one character each.
fn base64(bytes: &[u8]) -> Units {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for position in 0..4 {
            let unit = if position <= chunk.len() { ALPHABET[(triple >> (18 - 6 * position)) as usize & 63] } else { b'=' };
            output.push(u16::from(unit));
        }
    }
    output
}

/// A member of an object literal TypeScript passes to `JSON.stringify`.
enum Member<'a> {
    Text(&'a [u16]),
    Js(Js<'a>),
    /// JSON text written as it is.
    Raw(&'static str),
}

/// `value || default`.
fn or<'a>(value: Js<'a>, default: &'static str) -> Member<'a> {
    if value.truthy() { Member::Js(value) } else { Member::Raw(default) }
}

/// `JSON.stringify` of an object literal with these members in this order, as the bytes `fetch` sends; a member whose
/// value is `undefined` is left out.
fn json_object(members: &[(&str, Member<'_>)], budget: &Budget) -> Result<Vec<u8>, Fault> {
    let mut output = vec![u16::from(b'{')];
    for (name, member) in members {
        let mut value = Vec::new();
        match member {
            Member::Text(text) => js::json_string(text, &mut value, budget)?,
            Member::Raw(raw) => value = utf16(raw),
            Member::Js(Js::Undefined) => continue,
            Member::Js(Js::Value(member)) => match json::stringify(member, budget)? {
                Some(text) => value = units(&text),
                None => continue,
            },
            Member::Js(Js::Number(number)) => value = json::stringify(&Value::Number(*number), budget)?.map(|text| units(&text)).unwrap_or_default(),
            Member::Js(Js::Unit(unit)) => js::json_string(&[*unit], &mut value, budget)?,
        }
        if output.len() > 1 { output.push(u16::from(b',')); }
        budget.work(name.len() + value.len() + 1)?;
        output.extend(utf16(&format!("\"{name}\":")));
        output.extend(value);
    }
    output.push(u16::from(b'}'));
    Ok(lossy(&output).into_bytes())
}

/// The WebView's own `fetch(url, { method, headers, body })`, with the URL as TypeScript writes it. A header value
/// `fetch` refuses throws its `TypeError`.
fn fetch(url: &[u16], method: HttpMethod, headers: &[(&str, Units)], body: Vec<u8>, max_response_bytes: u64) -> Result<Need, Fault> {
    let mut wire = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let value = header_value(value).ok_or_else(|| thrown("TypeError: Invalid header value"))?;
        wire.push(((*name).to_owned(), value));
    }
    let request = HttpRequestSpec { method, url: lossy(url), headers: wire, body, response: ResponseKind::Buffered };
    Ok(Need::Http(HttpNeed { request, transport: Transport::WebView, max_response_bytes, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: None }))
}

/// A request `globalFetch` sends, or the text it returns as `data` for a request it fails before sending.
enum Fetch {
    Need(Need),
    Failed(Units),
}

/// `globalFetch(url, { method, headers, body })` in the app: `new URL` checks the URL, `Content-Type:
/// application/json` comes first and a header of the same name replaces it, and a URL with credentials, a header value
/// `fetch` refuses or a scheme it does not fetch fails before sending.
fn global_fetch(url: &[u16], method: HttpMethod, headers: &[(&str, Units)], body: Vec<u8>, transport: Transport, max_response_bytes: u64, budget: &Budget) -> Result<Fetch, Fault> {
    let url = match fetch_url(&lossy(url), budget)? {
        FetchUrl::Failed(error) => return Ok(Fetch::Failed(utf16(error))),
        FetchUrl::Refused => None,
        FetchUrl::Send(url) => Some(url),
    };
    let mut wire: Vec<(String, String)> = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Ok(Fetch::Failed(utf16("TypeError: Invalid header value"))) };
        match wire.iter_mut().find(|(existing, _)| existing == name) {
            Some(entry) => entry.1 = value,
            None => wire.push(((*name).to_owned(), value)),
        }
    }
    let Some(url) = url else { return Ok(Fetch::Failed(utf16("TypeError: Unsupported URL scheme"))) };
    let request = HttpRequestSpec { method, url, headers: wire, body, response: ResponseKind::Buffered };
    Ok(Fetch::Need(Need::Http(HttpNeed { request, transport, max_response_bytes, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: None })))
}

/// A completed response, or what `fetch` threw.
fn completed(reply: Reply, budget: &Budget) -> Result<HttpResponse, Fault> {
    match reply {
        Reply::Http(response) => {
            budget.work(response.body.len() + 1)?;
            Ok(response)
        }
        Reply::Failed { error } => Err(Fault::Thrown(units(&error))),
        _ => Err(ServiceError::Protocol("speech-reply").into()),
    }
}

fn ok(response: &HttpResponse) -> bool { (200..=299).contains(&response.status) }

fn joined(parts: &[&[u16]]) -> Units { parts.concat() }

enum Waiting {
    Nothing,
    Eleven,
    Translation(Box<Translation>),
    VoxQuery,
    VoxSynthesis,
    OpenAi,
    NovelAi,
    HfInference,
    HfWait,
    GptAsset,
    GptPath { audio: Units },
    GptSpeech,
    Fish,
    Finished,
}

enum Flow {
    Need(Need),
    Done(Option<Playback>),
}

/// One `sayTTS` call from the text the preprocessor hooks returned.
pub struct Speech {
    settings: Settings,
    mode: Mode,
    /// The text to speak, with its own charge: a translation replaces both, so a Hugging Face loop keeps one text.
    text: Units,
    text_charge: Charge,
    alerts: Vec<Units>,
    waiting: Waiting,
    held: Held,
    /// The text the caller's translation gave.
    translation: Option<Units>,
    translations: Vec<(Text, Text)>,
    cache_room: usize,
}

/// The owned-byte charge of a kept copy of `units` code units, taken before the copy is made.
fn charge_text(units: usize, budget: &Budget) -> Result<Charge, Error> {
    budget.work(units + 1)?;
    budget.reserve_owned(units.saturating_mul(2))
}

impl Speech {
    pub fn new(settings: Settings, text: &Text, budget: &Budget) -> Result<Self, ServiceError> {
        let text_charge = charge_text(text.len_units(), budget)?;
        let text = units(text);
        Ok(Self {
            mode: mode(&settings.mode),
            settings,
            text,
            text_charge,
            alerts: Vec::new(),
            waiting: Waiting::Nothing,
            held: Held::default(),
            translation: None,
            translations: Vec::new(),
            cache_room: 0,
        })
    }

    /// Also report translations to a caller with its own session cache. A retry can translate the
    /// previous result again, so bound the copies by the caller's cache budget.
    pub fn record_translations(mut self, bytes: usize) -> Self {
        self.cache_room = bytes;
        self
    }

    /// Replaces the text to speak, releasing the charge of the one it replaces.
    fn speak_text(&mut self, text: &[u16], budget: &Budget) -> Result<(), Fault> {
        self.text_charge = charge_text(text.len(), budget)?;
        self.text = text.to_vec();
        Ok(())
    }

    /// Speaks `translated` where the mode translates (VOICEVOX, and Hugging Face for a language other than `en`): the
    /// caller ran `runTranslator` in the WebView, so the embedded translation is never started and none of its needs
    /// occur. Every Hugging Face round after a wait speaks it again. Modes that do not translate ignore it.
    pub fn with_translation(mut self, translated: &Text, budget: &Budget) -> Result<Self, ServiceError> {
        self.translation = Some(self.held.text(translated, budget)?);
        Ok(self)
    }

    fn transport(&self) -> Transport { if self.settings.translation.use_plain_fetch { Transport::WebView } else { Transport::Native } }

    fn alert(&mut self, message: Units, budget: &Budget) -> Result<Flow, Fault> {
        self.held.charge(message.len(), budget)?;
        self.alerts.push(message);
        Ok(Flow::Done(None))
    }

    /// The alert `message` makes of a response body, charged before the body is decoded: `extra` units besides the
    /// body, whose decoders give at most one code unit per byte.
    fn alert_body(&mut self, body: &[u8], extra: usize, message: impl FnOnce(&[u8]) -> Result<Units, Fault>, budget: &Budget) -> Result<Flow, Fault> {
        self.held.charge(extra + body.len(), budget)?;
        self.alerts.push(message(body)?);
        Ok(Flow::Done(None))
    }

    fn play(&mut self, audio: Vec<u8>, mime: &str, gain: Option<f64>, budget: &Budget) -> Result<Flow, Fault> {
        let failure_prefix = if self.mode == Mode::OpenAi { self.settings.http_error.copy(budget)? } else { Text::from_str("TTS Error: ", budget)? };
        Ok(Flow::Done(Some(Playback { audio, mime: Text::from_str(mime, budget)?, gain, failure_prefix })))
    }

    fn begin(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        match self.mode {
            Mode::WebSpeech => Err(ServiceError::Protocol("speech-webspeech").into()),
            Mode::Vits => Err(ServiceError::Protocol("speech-vits").into()),
            Mode::Other => Ok(Flow::Done(None)),
            Mode::ElevenLabs => self.eleven(budget),
            // `translateVox`: toward Japanese.
            Mode::Voicevox => self.translate(session, utf16("ja"), true, budget),
            Mode::OpenAi => self.openai(budget),
            Mode::NovelAi => self.novelai(budget),
            Mode::HuggingFace => self.huggingface(session, budget),
            Mode::GptSovits => self.gpt_sovits(budget),
            Mode::FishSpeech => self.fish_speech(budget),
        }
    }

    /// `runTranslator(text, reverse, 'en', target)` on the live chat, alerting its errors.
    fn translate(&mut self, session: &mut Session, target: Units, reverse: bool, budget: &Budget) -> Result<Flow, Fault> {
        if let Some(translated) = self.translation.take() {
            let spoken = self.speak_text(&translated, budget);
            self.translation = Some(translated);
            spoken?;
            return self.speak_translated(budget);
        }
        let call = Call {
            entry: Entry::RunTranslator { from: Text::from_str("en", budget)?, target: js::text(&target, budget)? },
            text: js::text(&self.text, budget)?,
            reverse,
            live: true,
            error_mode: ErrorMode::Alert,
        };
        let mut machine = Box::new(Translation::new(&self.settings.translation, call, budget)?);
        let step = machine.start(session, budget)?;
        self.translated(machine, step, budget)
    }

    fn translated(&mut self, machine: Box<Translation>, step: Step<translation::Outcome>, budget: &Budget) -> Result<Flow, Fault> {
        match step {
            Step::Need(need) => {
                self.waiting = Waiting::Translation(machine);
                Ok(Flow::Need(need))
            }
            Step::Done(translation::Outcome::Threw(error)) => Err(Fault::Thrown(units(&error))),
            Step::Done(translation::Outcome::Returned { text, alert }) => {
                let spoken = units(&text);
                if let Some(alert) = alert {
                    self.alert(units(&alert), budget)?;
                } else {
                    let bytes = (self.text.len() + spoken.len()) * 2 + std::mem::size_of::<(Text, Text)>();
                    let repeated = self.translations.last().is_some_and(|(source, result)| {
                        source.units().eq(self.text.iter().copied()) && result.equals(&text)
                    });
                    if !repeated && bytes <= self.cache_room {
                        self.translations.push((js::text(&self.text, budget)?, text));
                        self.cache_room -= bytes;
                    }
                }
                self.speak_text(&spoken, budget)?;
                self.speak_translated(budget)
            }
        }
    }

    /// The request that follows the translation.
    fn speak_translated(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        if self.mode == Mode::Voicevox { self.vox_query(budget) } else { self.hf_inference(budget) }
    }

    fn eleven(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        let url = joined(&[&utf16("https://api.elevenlabs.io/v1/text-to-speech/"), &stored(&self.settings.speech, budget)?]);
        // `db.elevenLabKey || undefined`, which `fetch` sends as `undefined`.
        let key = if self.settings.eleven_labs_key.truthy() { stored(&self.settings.eleven_labs_key, budget)? } else { utf16("undefined") };
        let body = json_object(&[("text", Member::Text(&self.text)), ("model_id", Member::Raw("\"eleven_multilingual_v2\""))], budget)?;
        let need = fetch(&url, HttpMethod::Post, &[("Content-Type", utf16("application/json")), ("xi-api-key", key)], body, MAX_AUDIO_BYTES)?;
        self.waiting = Waiting::Eleven;
        Ok(Flow::Need(need))
    }

    fn eleven_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let response = completed(reply, budget)?;
        if ok(&response) {
            let mime = response.header("content-type").filter(|mime| !mime.is_empty()).unwrap_or_else(|| "audio/mpeg".to_owned());
            return self.play(response.body, &mime, None, budget);
        }
        self.alert_body(&response.body, 0, |body| Ok(utf16(&response_text(body, budget)?)), budget)
    }

    fn vox_url(&self, path: &str, budget: &Budget) -> Result<Units, Fault> {
        Ok(joined(&[&stored(&self.settings.voicevox_url, budget)?, &utf16(path)]))
    }

    fn vox_query(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        let speaker = stored(&self.settings.speech, budget)?;
        let url = joined(&[&self.vox_url("/audio_query?text=", budget)?, &self.text, &utf16("&speaker="), &speaker]);
        budget.work(url.len() + 1)?;
        let need = fetch(&url, HttpMethod::Post, &[("Content-Type", utf16("application/json"))], Vec::new(), MAX_JSON_BYTES)?;
        self.waiting = Waiting::VoxQuery;
        Ok(Flow::Need(need))
    }

    fn vox_query_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let response = completed(reply, budget)?;
        if response.status != 200 { return Ok(Flow::Done(None)); }
        let query = response_json(&response.body, budget)?;
        let query = Js::Value(&query);
        let config = Js::Value(&self.settings.voicevox);
        let body = json_object(&[
            ("accent_phrases", Member::Js(read(query, "accent_phrases", budget)?)),
            ("speedScale", Member::Js(read(config, "SPEED_SCALE", budget)?)),
            ("pitchScale", Member::Js(read(config, "PITCH_SCALE", budget)?)),
            ("volumeScale", Member::Js(read(config, "VOLUME_SCALE", budget)?)),
            ("intonationScale", Member::Js(read(config, "INTONATION_SCALE", budget)?)),
            ("prePhonemeLength", Member::Js(read(query, "prePhonemeLength", budget)?)),
            ("postPhonemeLength", Member::Js(read(query, "postPhonemeLength", budget)?)),
            ("outputSamplingRate", Member::Js(read(query, "outputSamplingRate", budget)?)),
            ("outputStereo", Member::Js(read(query, "outputStereo", budget)?)),
            ("kana", Member::Js(read(query, "kana", budget)?)),
        ], budget)?;
        let speaker = stored(&self.settings.speech, budget)?;
        let url = joined(&[&self.vox_url("/synthesis?speaker=", budget)?, &speaker]);
        let need = fetch(&url, HttpMethod::Post, &[("Content-Type", utf16("application/json"))], body, MAX_AUDIO_BYTES)?;
        self.waiting = Waiting::VoxSynthesis;
        Ok(Flow::Need(need))
    }

    fn vox_synthesis_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let response = completed(reply, budget)?;
        if response.status == 200 && response.header("content-type").as_deref() == Some("audio/wav") {
            return self.play(response.body, "audio/wav", None, budget);
        }
        Ok(Flow::Done(None))
    }

    fn openai(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        let settings = &self.settings;
        let enabled = match &settings.openai {
            Value::Undefined | Value::Null => false,
            config => read(Js::Value(config), "enabled", budget)?.truthy(),
        };
        let field = |name: &str| if enabled { read(Js::Value(&settings.openai), name, budget) } else { Ok(Js::Undefined) };
        let base = match field("baseURL")? {
            Js::Undefined | Js::Value(Value::Undefined | Value::Null) => Vec::new(),
            base => trim(&stored_js(base, budget)?).to_vec(),
        };
        let mut base = if base.is_empty() { utf16("https://api.openai.com/v1") } else { base };
        while base.last() == Some(&u16::from(b'/')) { base.pop(); }
        let key = [field("apiKey")?, Js::Value(&settings.openai_key)].into_iter().find(|value| value.truthy());
        let key = trim(&key.map_or(Ok(Vec::new()), |key| stored_js(key, budget))?).to_vec();
        let voice = field("voice")?;
        let voice = if voice.truthy() { voice } else { Js::Value(&settings.openai_voice) };
        let body = json_object(&[
            ("model", or(field("model")?, "\"tts-1\"")),
            ("input", Member::Text(&self.text)),
            ("voice", or(voice, "\"alloy\"")),
            ("response_format", or(field("format")?, "\"mp3\"")),
        ], budget)?;
        let mut headers = vec![("Content-Type", utf16("application/json"))];
        if !key.is_empty() { headers.push(("Authorization", joined(&[&utf16("Bearer "), &key]))); }
        let url = joined(&[&base, &utf16("/audio/speech")]);
        match global_fetch(&url, HttpMethod::Post, &headers, body, self.transport(), MAX_AUDIO_BYTES, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::OpenAi;
                Ok(Flow::Need(need))
            }
            Fetch::Failed(data) => self.openai_failed(data, budget),
        }
    }

    /// `data` is the text `globalFetch` returned, which `Buffer.from(data).toString()` reads back through UTF-8.
    fn openai_failed(&mut self, data: Units, budget: &Budget) -> Result<Flow, Fault> {
        let message = joined(&[&units(&self.settings.http_error), &utf16(&lossy(&data))]);
        self.alert(message, budget)
    }

    fn openai_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        match reply {
            Reply::Http(response) if ok(&response) => {
                budget.work(response.body.len() + 1)?;
                self.play(response.body, "audio/mpeg", None, budget)
            }
            Reply::Http(response) => {
                budget.work(response.body.len() + 1)?;
                let prefix = units(&self.settings.http_error);
                self.alert_body(&response.body, prefix.len(), |body| Ok(joined(&[&prefix, &buffer_text(body)])), budget)
            }
            Reply::Failed { error } => self.openai_failed(units(&error), budget),
            _ => Err(ServiceError::Protocol("speech-reply").into()),
        }
    }

    fn novelai(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        if self.text.is_empty() { return Ok(Flow::Done(None)); }
        let text = encode_uri_component(&self.text)?;
        let config = Js::Value(&self.settings.novelai);
        let seed = encode_uri_component(&stored_js(read(config, "voice", budget)?, budget)?)?;
        let version = stored_js(read(config, "version", budget)?, budget)?;
        let url = joined(&[&utf16(&format!("https://api.novelai.net/ai/generate-voice?text={text}&voice=-1&seed={seed}&opus=false&version=")), &version]);
        let authorization = joined(&[&utf16("Bearer "), &stored(&self.settings.novelai_key, budget)?]);
        match global_fetch(&url, HttpMethod::Get, &[("Authorization", authorization)], Vec::new(), self.transport(), MAX_AUDIO_BYTES, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::NovelAi;
                Ok(Flow::Need(need))
            }
            Fetch::Failed(_) => self.alert(utf16("Error fetching or decoding audio data"), budget),
        }
    }

    fn novelai_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        match reply {
            Reply::Http(response) if ok(&response) => {
                budget.work(response.body.len() + 1)?;
                self.play(response.body, "audio/wav", None, budget)
            }
            Reply::Http(_) | Reply::Failed { .. } => self.alert(utf16("Error fetching or decoding audio data"), budget),
            _ => Err(ServiceError::Protocol("speech-reply").into()),
        }
    }

    /// One round of the Hugging Face loop: the translation unless the language is `en`, then the request.
    fn huggingface(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let language = read(Js::Value(&self.settings.huggingface), "language", budget)?;
        if language.string().is_some_and(|language| language == utf16("en")) { return self.hf_inference(budget); }
        let target = stored_js(language, budget)?;
        self.translate(session, target, false, budget)
    }

    fn hf_inference(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        let model = stored_js(read(Js::Value(&self.settings.huggingface), "model", budget)?, budget)?;
        let url = joined(&[&utf16("https://api-inference.huggingface.co/models/"), &model]);
        let authorization = joined(&[&utf16("Bearer "), &stored(&self.settings.huggingface_key, budget)?]);
        let body = json_object(&[("inputs", Member::Text(&self.text))], budget)?;
        let need = fetch(&url, HttpMethod::Post, &[("Authorization", authorization), ("Content-Type", utf16("application/json"))], body, MAX_AUDIO_BYTES)?;
        self.waiting = Waiting::HfInference;
        Ok(Flow::Need(need))
    }

    fn hf_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let response = completed(reply, budget)?;
        if response.status == 503 && response.header("content-type").as_deref() == Some("application/json") {
            let data = response_json(&response.body, budget)?;
            let estimate = read(Js::Value(&data), "estimated_time", budget)?;
            if !estimate.truthy() { return Ok(Flow::Done(None)); }
            let ms = js_number(estimate, budget)? * 1000.0;
            self.waiting = Waiting::HfWait;
            return Ok(Flow::Need(Need::Wait { ms }));
        }
        if response.status >= 400 {
            let prefix = units(&self.settings.http_error);
            return self.alert_body(&response.body, prefix.len(), |body| Ok(joined(&[&prefix, &utf16(&response_text(body, budget)?)])), budget);
        }
        if response.status == 200 {
            let mime = response.header("content-type").filter(|mime| !mime.is_empty()).unwrap_or_else(|| "audio/wav".to_owned());
            return self.play(response.body, &mime, None, budget);
        }
        self.alert(utf16("Error fetching or decoding audio data"), budget)
    }

    fn gpt_url(&self, path: &str, budget: &Budget) -> Result<Units, Fault> {
        let base = stored_js(read(Js::Value(&self.settings.gpt_sovits), "url", budget)?, budget)?;
        Ok(joined(&[&base, &utf16(path)]))
    }

    fn gpt_auto_path(&self, budget: &Budget) -> Result<bool, Fault> {
        Ok(read(Js::Value(&self.settings.gpt_sovits), "use_auto_path", budget)?.truthy())
    }

    fn gpt_sovits(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        let reference = read(Js::Value(&self.settings.gpt_sovits), "ref_audio_data", budget)?;
        // `loadAsset(id)` calls `id.startsWith` first.
        let id = match read(reference, "assetId", budget)? {
            Js::Undefined | Js::Value(Value::Undefined) => return Err(thrown("TypeError: Cannot read properties of undefined (reading 'startsWith')")),
            Js::Value(Value::Null) => return Err(thrown("TypeError: Cannot read properties of null (reading 'startsWith')")),
            id => stored_js(id, budget)?,
        };
        self.waiting = Waiting::GptAsset;
        Ok(Flow::Need(Need::ReadAsset(AssetRef(js::text(&id, budget)?))))
    }

    /// The reference voice, or what `loadAsset` threw.
    fn gpt_asset_replied(&mut self, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let bytes = match reply {
            Reply::Asset(bytes) => bytes,
            Reply::Failed { error } => return Err(Fault::Thrown(units(&error))),
            _ => return Err(ServiceError::Protocol("speech-reply").into()),
        };
        budget.work(bytes.len() + 1)?;
        let audio = base64(&bytes);
        self.held.charge(audio.len(), budget)?;
        if !self.gpt_auto_path(budget)? {
            let path = stored_js(read(Js::Value(&self.settings.gpt_sovits), "ref_audio_path", budget)?, budget)?;
            return self.gpt_speech(audio, path, budget);
        }
        let url = self.gpt_url("/get_path", budget)?;
        // `plainFetchDeforce`: always the native client.
        match global_fetch(&url, HttpMethod::Get, &[("Content-Type", utf16("application/json"))], Vec::new(), Transport::Native, MAX_JSON_BYTES, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::GptPath { audio };
                Ok(Flow::Need(need))
            }
            Fetch::Failed(_) => Err(thrown("Error: Failed to Auto get path")),
        }
    }

    fn gpt_path_replied(&mut self, audio: Units, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let failed = || thrown("Error: Failed to Auto get path");
        let response = match reply {
            Reply::Http(response) => response,
            Reply::Failed { .. } => return Err(failed()),
            _ => return Err(ServiceError::Protocol("speech-reply").into()),
        };
        let data = match response_json(&response.body, budget) {
            Ok(data) => data,
            Err(Fault::Thrown(_)) => return Err(failed()),
            Err(stop) => return Err(stop),
        };
        if !ok(&response) { return Err(failed()); }
        // A value of the response, joined as `+` joins it.
        let base = to_string(read(Js::Value(&data), "message", budget)?, budget)?;
        self.gpt_speech(audio, base, budget)
    }

    fn gpt_speech(&mut self, audio: Units, base: Units, budget: &Budget) -> Result<Flow, Fault> {
        let config = Js::Value(&self.settings.gpt_sovits);
        let reference = read(config, "ref_audio_data", budget)?;
        let file = stored_js(read(reference, "fileName", budget)?, budget)?;
        let path = joined(&[&base, &utf16("/public/audio/"), &file]);
        let use_prompt = read(config, "use_prompt", budget)?;
        let long_audio = read(config, "use_long_audio", budget)?;
        let reference_free = if long_audio.truthy() { Member::Js(long_audio) } else { Member::Raw(if use_prompt.truthy() { "false" } else { "true" }) };
        let prompt = if use_prompt.truthy() { read(config, "prompt", budget)? } else { Js::Undefined };
        let body = json_object(&[
            ("text", Member::Text(&self.text)),
            ("text_lang", Member::Js(read(config, "text_lang", budget)?)),
            ("ref_audio_path", Member::Text(&path)),
            ("ref_audio_name", Member::Js(read(reference, "fileName", budget)?)),
            ("ref_audio_data", Member::Text(&audio)),
            ("prompt_text", Member::Js(prompt)),
            ("prompt_lang", Member::Js(read(config, "prompt_lang", budget)?)),
            ("top_p", Member::Js(read(config, "top_p", budget)?)),
            ("temperature", Member::Js(read(config, "temperature", budget)?)),
            ("speed_factor", Member::Js(read(config, "speed", budget)?)),
            ("top_k", Member::Js(read(config, "top_k", budget)?)),
            ("text_split_method", Member::Js(read(config, "text_split_method", budget)?)),
            ("parallel_infer", Member::Raw("true")),
            ("ref_free", reference_free),
        ], budget)?;
        let url = self.gpt_url("/tts", budget)?;
        match global_fetch(&url, HttpMethod::Post, &[("Content-Type", utf16("application/json"))], body, self.transport(), MAX_AUDIO_BYTES, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::GptSpeech;
                Ok(Flow::Need(need))
            }
            Fetch::Failed(_) => Err(thrown(BUFFER_OF_UNDEFINED)),
        }
    }

    /// The gain node's value: none where `volume` is `undefined` or `1.0`. A stored array or object reads as absent.
    fn gain(&self, budget: &Budget) -> Result<Option<f64>, Fault> {
        Ok(match read(Js::Value(&self.settings.gpt_sovits), "volume", budget)? {
            Js::Undefined | Js::Value(Value::Undefined) => None,
            Js::Value(Value::Number(volume)) if *volume == 1.0 => None,
            Js::Value(Value::Null) => Some(0.0),
            Js::Value(volume) => volume.stored_number(budget)?,
            other => Some(js_number(other, budget)?),
        })
    }

    /// The `/tts` answer of GPT-SoVITS and Fish Audio: audio for a success; otherwise TypeScript throws `new Error` of the
    /// body decoded as text, whose `String` is `Error` alone for an empty text, or, for a request that failed, the error
    /// of `Buffer.from(undefined)`.
    fn synthesis_replied(&mut self, reply: Reply, mime: &str, gain: Option<f64>, budget: &Budget) -> Result<Flow, Fault> {
        const THROWN: &str = "TTS Error: Error";
        match reply {
            Reply::Http(response) => {
                budget.work(response.body.len() + 1)?;
                if ok(&response) { return self.play(response.body, mime, gain, budget); }
                self.alert_body(&response.body, THROWN.len() + 2, |body| {
                    let text = buffer_text(body);
                    Ok(if text.is_empty() { utf16(THROWN) } else { joined(&[&utf16(THROWN), &utf16(": "), &text]) })
                }, budget)
            }
            Reply::Failed { .. } => Err(thrown(BUFFER_OF_UNDEFINED)),
            _ => Err(ServiceError::Protocol("speech-reply").into()),
        }
    }

    fn fish_speech(&mut self, budget: &Budget) -> Result<Flow, Fault> {
        let config = Js::Value(&self.settings.fish_speech);
        let id = read(read(config, "model", budget)?, "_id", budget)?;
        if id.string().is_some_and(|id| id.is_empty()) { return Err(thrown("Error: FishSpeech Model is not selected")); }
        let body = json_object(&[
            ("text", Member::Text(&self.text)),
            ("reference_id", Member::Js(id)),
            ("chunk_length", Member::Js(read(config, "chunk_length", budget)?)),
            ("normalize", Member::Js(read(config, "normalize", budget)?)),
            ("format", Member::Raw("\"mp3\"")),
            ("mp3_bitrate", Member::Raw("192")),
        ], budget)?;
        let authorization = joined(&[&utf16("Bearer "), &stored(&self.settings.fish_speech_key, budget)?]);
        let headers = [("Content-Type", utf16("application/json")), ("Authorization", authorization)];
        match global_fetch(&utf16("https://api.fish.audio/v1/tts"), HttpMethod::Post, &headers, body, self.transport(), MAX_AUDIO_BYTES, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::Fish;
                Ok(Flow::Need(need))
            }
            Fetch::Failed(_) => Err(thrown(BUFFER_OF_UNDEFINED)),
        }
    }

    fn settle(&mut self, flow: Result<Flow, Fault>, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        let playback = match flow {
            Ok(Flow::Need(need)) => return Ok(Step::Need(need)),
            Ok(Flow::Done(playback)) => playback,
            Err(Fault::Thrown(error)) => {
                self.waiting = Waiting::Finished;
                let message = joined(&[&utf16("TTS Error: "), &error]);
                self.held.charge(message.len(), budget)?;
                self.alerts.push(message);
                None
            }
            Err(Fault::Stop(error)) => {
                self.waiting = Waiting::Finished;
                return Err(error);
            }
        };
        self.waiting = Waiting::Finished;
        let alerts = self.alerts.iter().map(|alert| js::text(alert, budget)).collect::<Result<Vec<_>, _>>()?;
        Ok(Step::Done(Outcome { alerts, playback, translations: std::mem::take(&mut self.translations) }))
    }
}

impl Machine for Speech {
    type Context = Session;
    type Output = Outcome;

    fn start(&mut self, session: &mut Session, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        if !matches!(self.waiting, Waiting::Nothing) { return Err(ServiceError::Protocol("speech-step-order")); }
        self.waiting = Waiting::Finished;
        budget.check()?;
        let flow = self.begin(session, budget);
        self.settle(flow, budget)
    }

    fn resume(&mut self, session: &mut Session, reply: Reply, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        let waiting = std::mem::replace(&mut self.waiting, Waiting::Finished);
        if matches!(waiting, Waiting::Nothing | Waiting::Finished) { return Err(ServiceError::Protocol("speech-step-order")); }
        if matches!(reply, Reply::Cancelled) { return Err(ServiceError::Cancelled); }
        budget.check()?;
        let flow = match waiting {
            Waiting::Translation(mut machine) => match machine.resume(session, reply, budget) {
                Ok(step) => self.translated(machine, step, budget),
                Err(error) => Err(error.into()),
            },
            Waiting::Eleven => self.eleven_replied(reply, budget),
            Waiting::VoxQuery => self.vox_query_replied(reply, budget),
            Waiting::VoxSynthesis => self.vox_synthesis_replied(reply, budget),
            Waiting::OpenAi => self.openai_replied(reply, budget),
            Waiting::NovelAi => self.novelai_replied(reply, budget),
            Waiting::HfInference => self.hf_replied(reply, budget),
            Waiting::HfWait => match reply {
                Reply::Waited => self.huggingface(session, budget),
                _ => Err(ServiceError::Protocol("speech-reply").into()),
            },
            Waiting::GptAsset => self.gpt_asset_replied(reply, budget),
            Waiting::GptPath { audio } => self.gpt_path_replied(audio, reply, budget),
            Waiting::GptSpeech => {
                let gain = self.gain(budget);
                match gain {
                    Ok(gain) => self.synthesis_replied(reply, "audio/wav", gain, budget),
                    Err(fault) => Err(fault),
                }
            }
            Waiting::Fish => self.synthesis_replied(reply, "audio/mpeg", None, budget),
            Waiting::Nothing | Waiting::Finished => unreachable!(),
        };
        self.settle(flow, budget)
    }
}
