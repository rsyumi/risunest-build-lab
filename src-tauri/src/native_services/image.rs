//! One image generation or model list per session. The page owns its current settings, the kei
//! account write, fetch in the WebView and the visible effects of the result.

use super::{assets::read_asset, http::NativeHttp, raw_frame, Caps, Driver, NeedServer, Policy, Pool, RawUnavailable,
    ServiceResponse, WireReply, WireText, UNSERVED};
use risunest_ir::{budget::Charge, clock::System, json, rng::OsEntropy, Budget, Text, Value};
use risunest_services::exchange::{Machine, Need, Reply, ServiceError, Step};
use risunest_services::image::{Alert, Call, Device, Generated, Generation, ImageModel, ModelList,
    Orientation, Outcome, Returned, Session, Settings, WavespeedModels};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::{AppHandle, Manager, Runtime, State};

// Android must hold the base64 reply beside the bytes. The same room covers
// the image text returned to the page and the machine's live references. The page runs three calls at once; the other
// sessions are for calls it no longer waits for because their server does not answer.
const CAPS: Caps = Caps { sessions: 6, session_bytes: 512 << 20, response_bytes: 128 << 20 };

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ImageRequest {
    Models { #[serde(rename = "wavespeedModels")] key: WireText },
    Generate(GenerationRequest),
}

impl ImageRequest {
    fn machine(self, budget: &Budget) -> Result<ImageCall, ServiceError> {
        Ok(match self {
            Self::Models { key } => ImageCall::Models(WavespeedModels::new(key.text(budget)?)),
            Self::Generate(request) => ImageCall::Generate(request.generation(budget)?),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GenerationRequest {
    settings: String,
    prompt: WireText,
    negative: WireText,
    return_sd_data: WireText,
    orientation: Option<String>,
    /// The JSON of a list, which carries a lone surrogate as an escape.
    characters: Option<String>,
    use_coords: Option<bool>,
    character_image: Option<WireText>,
    hub_url: WireText,
    fallback_token: Option<WireText>,
}

impl GenerationRequest {
    fn generation(self, budget: &Budget) -> Result<Generation, ServiceError> {
        let settings = Settings::from_database(&json::parse_json(&self.settings, budget)?, budget)?.with_device(Device {
            hub_url: self.hub_url.text(budget)?,
            fallback_token: self.fallback_token.as_ref().map(|token| token.text(budget)).transpose()?,
        });
        let call = Call {
            prompt: self.prompt.text(budget)?,
            negative: self.negative.text(budget)?,
            return_sd_data: self.return_sd_data.text(budget)?,
            orientation: match self.orientation.as_deref() {
                Some("landscape") => Some(Orientation::Landscape),
                Some("portrait") => Some(Orientation::Portrait),
                _ => None,
            },
            characters: match self.characters {
                Some(characters) => json::parse_json(&characters, budget)?,
                None => Value::Undefined,
            },
            use_coords: self.use_coords,
            character_image: self.character_image.as_ref().map(|image| image.text(budget)).transpose()?,
        };
        Generation::new(settings, call, budget)
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WireOutcome {
    False { returned: bool },
    Returned { returned: WireText },
    Threw { threw: WireText },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum WireAlert {
    Message { message: WireText },
    Error { error: WireText },
}

#[derive(Debug, Serialize)]
struct WireEmotion {
    image: WireText,
    time: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireGenerated {
    outcome: WireOutcome,
    alerts: Vec<WireAlert>,
    emotion: Option<WireEmotion>,
}

enum ImageCall {
    Generate(Generation),
    Models(WavespeedModels),
}

enum Output {
    Generated(Generated),
    Models(ModelList),
}

fn output<T>(step: Step<T>, wrap: fn(T) -> Output) -> Step<Output> {
    match step {
        Step::Need(need) => Step::Need(need),
        Step::Done(value) => Step::Done(wrap(value)),
    }
}

impl Machine for ImageCall {
    type Context = Session;
    type Output = Output;

    fn start(&mut self, context: &mut Session, budget: &Budget) -> Result<Step<Output>, ServiceError> {
        Ok(match self {
            Self::Generate(call) => output(call.start(context, budget)?, Output::Generated),
            Self::Models(call) => output(call.request(budget)?, Output::Models),
        })
    }

    fn resume(&mut self, context: &mut Session, reply: Reply, budget: &Budget) -> Result<Step<Output>, ServiceError> {
        Ok(match self {
            Self::Generate(call) => output(call.resume(context, reply, budget)?, Output::Generated),
            Self::Models(call) => Step::Done(Output::Models(call.response(reply, budget)?)),
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct WireModel {
    model_id: String,
    name: String,
    base_price: serde_json::Value,
    r#type: &'static str,
    #[serde(rename = "supportsImageInput")]
    supports_image_input: bool,
    #[serde(rename = "supportsLoras")]
    supports_loras: bool,
}

fn model(row: &ImageModel) -> WireModel {
    let text = |value: &Text| value.as_unicode().map(str::to_owned)
        .unwrap_or_else(|| String::from_utf16_lossy(&value.units().collect::<Vec<_>>()));
    WireModel {
        model_id: text(&row.model_id),
        name: text(&row.name),
        base_price: match &row.base_price {
            risunest_ir::Value::Number(value) => (*value).into(),
            risunest_ir::Value::Text(value) => text(value).into(),
            _ => serde_json::Value::Null,
        },
        r#type: row.kind,
        supports_image_input: row.kind == "image-to-image",
        supports_loras: row.supports_loras,
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum WireOutput {
    Image(WireGenerated),
    Models { models: Vec<WireModel> },
    Error { error: &'static str },
}

fn generated(result: Output) -> WireOutput {
    let result = match result {
        Output::Generated(image) => image,
        Output::Models(ModelList::Models(rows)) => return WireOutput::Models { models: rows.as_slice().iter().map(model).collect() },
        Output::Models(ModelList::Fetch) => return WireOutput::Error { error: "fetch" },
        Output::Models(ModelList::Parse) => return WireOutput::Error { error: "parse" },
        Output::Models(ModelList::Invalid) => return WireOutput::Error { error: "invalid" },
    };
    let outcome = match result.outcome {
        Outcome::Resolved(Returned::False) => WireOutcome::False { returned: false },
        Outcome::Resolved(Returned::Text(text)) => WireOutcome::Returned { returned: WireText::of(&text) },
        Outcome::Rejected(error) => WireOutcome::Threw { threw: WireText::of(&error) },
    };
    let alerts = result.alerts.into_iter().map(|alert| match alert {
        Alert::Message(text) => WireAlert::Message { message: WireText::of(&text) },
        Alert::Error(text) => WireAlert::Error { error: WireText::of(&text) },
    }).collect();
    let emotion = result.emotion.map(|entry| WireEmotion { image: WireText::of(&entry.image), time: entry.time });
    WireOutput::Image(WireGenerated { outcome, alerts, emotion })
}

struct ImageNeeds<R: Runtime>(AppHandle<R>);

impl<R: Runtime> NeedServer for ImageNeeds<R> {
    fn serve(&self, need: Need, budget: &Budget) -> Result<(Reply, Option<Charge>), ServiceError> {
        budget.work(1)?;
        let result = match need {
            Need::ReadAsset(asset) => {
                let key = String::from_utf16_lossy(&asset.0.units().collect::<Vec<_>>());
                read_asset(&self.0, &key, CAPS.response_bytes, budget).map(Reply::Asset)
            }
            Need::ArchiveImage { archive, max_entry_bytes } => {
                archive_image(&archive, max_entry_bytes, budget).map(Reply::ArchiveImage)
            }
            Need::Letterbox { image, side } => {
                crate::native_media::provider_image::letterbox_png(&self.0.state(), &image, side).map(Reply::Png)
            }
            _ => return Err(ServiceError::Protocol(UNSERVED)),
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(message) => Reply::Failed { error: Text::from_str(&message, budget)? },
        };
        let charge = match &reply {
            Reply::Png(bytes) | Reply::Asset(bytes) | Reply::ArchiveImage(Some(bytes)) => Some(budget.reserve_owned(bytes.len())?),
            _ => None,
        };
        Ok((reply, charge))
    }
}

// Read raw entries so a mismatched CRC doesn't reject a picture the page
// accepts. Even an entry after the selected one can fail the whole archive.
fn archive_image(bytes: &[u8], limit: u64, budget: &Budget) -> Result<Option<Vec<u8>>, String> {
    use std::io::{Cursor, Read};
    const INVALID: &str = "Error: invalid zip data";
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| INVALID)?;
    let mut selected = None;
    let mut image = None;
    let mut buffer = [0; 16 * 1024];
    // Large compressed entries complete after the synchronous ones in fflate.
    for deferred in [false, true] {
        for index in 0..zip.len() {
            budget.work(1).map_err(|_| INVALID)?;
            let entry = zip.by_index_raw(index).map_err(|_| INVALID)?;
            let size = entry.size();
            let offset = usize::try_from(entry.central_header_start()).map_err(|_| INVALID)?;
            let flags = *bytes.get(offset + 9).ok_or(INVALID)?;
            let method = u16::from_le_bytes(bytes.get(offset + 10..offset + 12).ok_or(INVALID)?.try_into().unwrap());
            if !matches!(method, 0 | 8) {
                return Err(format!("Error: unknown compression type {method}"));
            }
            let worker = method == 8 && size >= 512 * 1024 && entry.compressed_size() <= size.saturating_mul(4) / 5;
            if worker != deferred { continue; }
            let name = if flags & 8 == 0 {
                entry.name_raw().iter().copied().map(char::from).collect::<String>()
            } else {
                String::from_utf8_lossy(entry.name_raw()).strip_prefix('\u{feff}')
                    .map(str::to_owned).unwrap_or_else(|| String::from_utf8_lossy(entry.name_raw()).into_owned())
            };
            if selected.is_none() && name.rsplit_once('.').is_some_and(|(_, ext)| {
                ["jpg", "jpeg", "png"].iter().any(|candidate| ext.eq_ignore_ascii_case(candidate))
            }) {
                selected = Some(name.clone());
            }
            let keep = selected.as_ref() == Some(&name);
            if keep { image = Some(Vec::new()); }
            let mut reader: Box<dyn Read + '_> = if method == 8 {
                Box::new(flate2::read::DeflateDecoder::new(entry))
            } else {
                Box::new(entry)
            };
            let mut total = 0;
            loop {
                let count = reader.read(&mut buffer).map_err(|_| INVALID)?;
                if count == 0 { break; }
                budget.work(count).map_err(|_| INVALID)?;
                total += count as u64;
                if total > limit { return Err(INVALID.to_owned()); }
                if keep {
                    let output = image.as_mut().unwrap();
                    let take = if method == 8 { (size.saturating_sub(output.len() as u64)).min(count as u64) as usize } else { count };
                    output.extend_from_slice(&buffer[..take]);
                }
            }
        }
    }
    Ok(image)
}

fn session() -> Session {
    Session::new(Box::new(System), Box::new(OsEntropy))
}

pub(crate) struct ImageState(Driver<ImageCall>);

impl ImageState {
    pub(crate) fn new<R: Runtime>(app: &AppHandle<R>) -> Self {
        Self::with_server(session(), NativeHttp::default(), CAPS, Arc::new(ImageNeeds(app.clone())))
    }

    fn with_server(context: Session, http: NativeHttp, caps: Caps, server: Arc<dyn NeedServer>) -> Self {
        let pool = Pool::new(caps.sessions * caps.session_bytes);
        Self(Driver::new(context, http, caps, pool).with_policy(Policy::PER_NEED).replying_raw().serving(server))
    }

    pub(crate) fn reset(&self) {
        self.0.reset(session());
    }

    #[cfg(test)]
    async fn start(&self, request: ImageRequest) -> ImageResponse {
        self.0.start(move |budget| request.machine(budget)).await.respond(generated)
    }
}

type ImageResponse = ServiceResponse<WireOutput>;

#[tauri::command]
pub(crate) async fn native_image_start(state: State<'_, ImageState>, request: ImageRequest, on_started: tauri::ipc::Channel<u32>)
    -> Result<ImageResponse, String> { let _command = risunest_ir::wait_span!("cmd:native_image_start");
    let run = state.0.start_observed(move |budget| request.machine(budget), |id| { let _ = on_started.send(id); });
    Ok(Box::pin(run).await.respond(generated).logged("native_image_start"))
}

#[tauri::command]
pub(crate) async fn native_image_resume(state: State<'_, ImageState>, session: u32, reply: WireReply) -> Result<ImageResponse, String> { let _command = risunest_ir::wait_span!("cmd:native_image_resume");
    Ok(Box::pin(state.0.resume(session, reply)).await.respond(generated).logged("native_image_resume"))
}

#[tauri::command]
pub(crate) async fn native_image_resume_raw(state: State<'_, ImageState>, request: tauri::ipc::Request<'_>) -> Result<ImageResponse, RawUnavailable> { let _command = risunest_ir::wait_span!("cmd:native_image_resume_raw");
    let frame = raw_frame(request.body())?;
    Ok(Box::pin(state.0.resume_raw(frame)).await.respond(generated).logged("native_image_resume_raw"))
}

#[tauri::command]
pub(crate) async fn native_image_cancel(state: State<'_, ImageState>, session: u32) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:native_image_cancel");
    state.0.cancel(session);
    Ok(())
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
