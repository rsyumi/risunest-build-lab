//! The voice lists the character settings read: `getElevenTTSVoices`, `getVOICEVOXVoices`, `getNovelAIVoices` and
//! `oaiVoices` (`src/ts/process/tts.ts`), and the Fish Audio models `getFishSpeechModels` lists
//! (`src/lib/SideBars/CharConfig.svelte`). The WebSpeech list is the WebView's own (`speech-webspeech`).

use super::{fetch, stored};
use crate::exchange::{Machine, Need, Reply, ServiceError, Step};
use crate::js::{self, read, response_json, thrown, to_string, units, utf16, Fault, Js};
use risunest_ir::budget::OwnedVec;
use risunest_ir::chat::copy_value;
use risunest_ir::provider::HttpMethod;
use risunest_ir::{json, Budget, Text, Value};

/// The largest list response a request accepts.
const MAX_LIST_BYTES: u64 = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Voices { ElevenLabs, Voicevox, NovelAi, OpenAi, FishSpeech, WebSpeech }

/// The database fields the lists read, each as stored; a missing field is [`Value::Undefined`].
pub struct VoiceSettings {
    /// `elevenLabKey`.
    pub eleven_labs_key: Value,
    /// `voicevoxUrl`.
    pub voicevox_url: Value,
    /// `fishSpeechKey`.
    pub fish_speech_key: Value,
}

#[derive(Debug)]
pub enum VoiceOutcome {
    /// The value the function returned; the Fish Audio list is the value it assigns.
    Returned(Value),
    /// The function threw: `String(error)`.
    Threw(Text),
}

#[derive(PartialEq, Eq)]
enum State { Ready, Waiting, Finished }

/// One call of a list function.
pub struct VoiceList {
    list: Voices,
    settings: VoiceSettings,
    state: State,
}

const NOVELAI_VOICES: &str = r#"[{"gender":"UNISEX","voices":["Anananan"]},{"gender":"FEMALE","voices":["Aini","Orea","Claea","Lim","Aurae","Naia"]},{"gender":"MALE","voices":["Aulon","Elei","Ogma","Raid","Pega","Lam"]}]"#;
const OPENAI_VOICES: &str = r#"["alloy","echo","fable","onyx","nova","shimmer"]"#;

fn owned(value: Js<'_>, budget: &Budget) -> Result<Value, Fault> {
    Ok(match value {
        Js::Undefined => Value::Undefined,
        Js::Value(value) => copy_value(value, 0, budget)?,
        Js::Number(number) => Value::Number(number),
        Js::Unit(unit) => Value::Text(js::text(&[unit], budget)?),
    })
}

fn object(members: Vec<(&str, Value)>, budget: &Budget) -> Result<Value, Fault> {
    let mut properties = OwnedVec::new(budget)?;
    for (name, value) in members { properties.push((Text::from_str(name, budget)?, value))?; }
    Ok(Value::Object(properties))
}

fn array(items: Vec<Value>, budget: &Budget) -> Result<Value, Fault> {
    let mut values = OwnedVec::new(budget)?;
    for item in items { values.push(item)?; }
    Ok(Value::Array(values))
}

/// `value.map` on a value that is not an array: a read of `null` or `undefined`, otherwise a call of a value that is
/// not a function.
fn not_mapped(value: Js<'_>, name: &str, budget: &Budget) -> Fault {
    match read(value, "map", budget) {
        Err(fault) => fault,
        Ok(_) => thrown(&format!("TypeError: {name}.map is not a function")),
    }
}

impl VoiceList {
    pub fn new(list: Voices, settings: VoiceSettings) -> Self { Self { list, settings, state: State::Ready } }

    fn eleven_labs(&self, budget: &Budget) -> Result<Need, Fault> {
        let key = if self.settings.eleven_labs_key.truthy() { stored(&self.settings.eleven_labs_key, budget)? } else { utf16("undefined") };
        fetch(&utf16("https://api.elevenlabs.io/v1/voices"), HttpMethod::Get, &[("xi-api-key", key)], Vec::new(), MAX_LIST_BYTES)
    }

    fn voicevox(&self, budget: &Budget) -> Result<Need, Fault> {
        let mut url = stored(&self.settings.voicevox_url, budget)?;
        url.extend(utf16("/speakers"));
        fetch(&url, HttpMethod::Get, &[], Vec::new(), MAX_LIST_BYTES)
    }

    fn fish_speech(&self, budget: &Budget) -> Result<Need, Fault> {
        let mut authorization = utf16("Bearer ");
        authorization.extend(stored(&self.settings.fish_speech_key, budget)?);
        fetch(&utf16("https://api.fish.audio/model?self=true"), HttpMethod::Get, &[("Authorization", authorization)], Vec::new(), MAX_LIST_BYTES)
    }

    fn body(reply: Reply, budget: &Budget) -> Result<Value, Fault> {
        match reply {
            Reply::Http(response) => response_json(&response.body, budget),
            Reply::Failed { error } => Err(Fault::Thrown(units(&error))),
            _ => Err(ServiceError::Protocol("speech-reply").into()),
        }
    }

    fn eleven_labs_replied(reply: Reply, budget: &Budget) -> Result<Value, Fault> {
        let data = Self::body(reply, budget)?;
        owned(read(Js::Value(&data), "voices", budget)?, budget)
    }

    /// `{ name, list }` for each speaker, `list` being the JSON of its styles as `{ name, id }` with the id as text, after
    /// `{ name: "None", list: null }`.
    fn voicevox_replied(reply: Reply, budget: &Budget) -> Result<Value, Fault> {
        let data = Self::body(reply, budget)?;
        let Value::Array(speakers) = &data else { return Err(not_mapped(Js::Value(&data), "speakerList", budget)) };
        let mut listed = vec![object(vec![("name", Value::Text(Text::from_str("None", budget)?)), ("list", Value::Null)], budget)?];
        for speaker in speakers.as_slice() {
            let styles = read(Js::Value(speaker), "styles", budget)?;
            let Js::Value(Value::Array(styles)) = styles else { return Err(not_mapped(styles, "speaker.styles", budget)) };
            let mut list = utf16("[");
            for (index, style) in styles.as_slice().iter().enumerate() {
                let name = read(Js::Value(style), "name", budget)?;
                let id = to_string(read(Js::Value(style), "id", budget)?, budget)?;
                if index != 0 { list.push(u16::from(b',')); }
                list.push(u16::from(b'{'));
                if let Some(name) = json::stringify(&owned(name, budget)?, budget)? {
                    list.extend(utf16("\"name\":"));
                    list.extend(units(&name));
                    list.push(u16::from(b','));
                }
                list.extend(utf16("\"id\":"));
                js::json_string(&id, &mut list, budget)?;
                list.push(u16::from(b'}'));
            }
            list.push(u16::from(b']'));
            budget.work(list.len() + 1)?;
            let name = owned(read(Js::Value(speaker), "name", budget)?, budget)?;
            listed.push(object(vec![("name", name), ("list", Value::Text(js::text(&list, budget)?))], budget)?);
        }
        array(listed, budget)
    }

    /// `{ _id, title, description }` of each item, each `''` where it is falsy; an empty list for any failure.
    fn fish_speech_replied(reply: Reply, budget: &Budget) -> Result<Value, Fault> {
        let models = (|| -> Result<Vec<Value>, Fault> {
            let data = Self::body(reply, budget)?;
            let Js::Value(Value::Array(items)) = read(Js::Value(&data), "items", budget)? else { return Ok(Vec::new()) };
            let mut models = Vec::new();
            for item in items.as_slice() {
                let mut members = Vec::new();
                for name in ["_id", "title", "description"] {
                    let value = read(Js::Value(item), name, budget)?;
                    members.push((name, if value.truthy() { owned(value, budget)? } else { Value::Text(Text::from_str("", budget)?) }));
                }
                models.push(object(members, budget)?);
            }
            Ok(models)
        })();
        match models {
            Ok(models) => array(models, budget),
            Err(Fault::Thrown(_)) => array(Vec::new(), budget),
            Err(stop) => Err(stop),
        }
    }

    fn settle(&mut self, result: Result<Value, Fault>, budget: &Budget) -> Result<Step<VoiceOutcome>, ServiceError> {
        self.state = State::Finished;
        match result {
            Ok(value) => Ok(Step::Done(VoiceOutcome::Returned(value))),
            Err(Fault::Thrown(error)) => Ok(Step::Done(VoiceOutcome::Threw(js::text(&error, budget)?))),
            Err(Fault::Stop(error)) => Err(error),
        }
    }
}

impl Machine for VoiceList {
    type Context = ();
    type Output = VoiceOutcome;

    fn start(&mut self, _: &mut (), budget: &Budget) -> Result<Step<VoiceOutcome>, ServiceError> {
        if self.state != State::Ready { return Err(ServiceError::Protocol("speech-step-order")); }
        self.state = State::Finished;
        budget.check()?;
        let need = match self.list {
            Voices::WebSpeech => return Err(ServiceError::Protocol("speech-webspeech")),
            Voices::NovelAi => return self.settle(json::parse_json(NOVELAI_VOICES, budget).map_err(Fault::from), budget),
            Voices::OpenAi => return self.settle(json::parse_json(OPENAI_VOICES, budget).map_err(Fault::from), budget),
            Voices::ElevenLabs => self.eleven_labs(budget),
            Voices::Voicevox => self.voicevox(budget),
            Voices::FishSpeech => match self.fish_speech(budget) {
                Err(Fault::Thrown(_)) => return self.settle(array(Vec::new(), budget), budget),
                need => need,
            },
        };
        match need {
            Ok(need) => {
                self.state = State::Waiting;
                Ok(Step::Need(need))
            }
            Err(fault) => self.settle(Err(fault), budget),
        }
    }

    fn resume(&mut self, _: &mut (), reply: Reply, budget: &Budget) -> Result<Step<VoiceOutcome>, ServiceError> {
        if self.state != State::Waiting { return Err(ServiceError::Protocol("speech-step-order")); }
        self.state = State::Finished;
        if matches!(reply, Reply::Cancelled) { return Err(ServiceError::Cancelled); }
        budget.check()?;
        let result = match self.list {
            Voices::ElevenLabs => Self::eleven_labs_replied(reply, budget),
            Voices::Voicevox => Self::voicevox_replied(reply, budget),
            Voices::FishSpeech => Self::fish_speech_replied(reply, budget),
            Voices::NovelAi | Voices::OpenAi | Voices::WebSpeech => unreachable!(),
        };
        self.settle(result, budget)
    }
}
