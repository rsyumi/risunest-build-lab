//! The post-output emotion or image view. The initiating page can consume this ticket's work once, after
//! speech, output listeners and the decision to continue. Neither the plan nor the result is journaled.

use super::{
    aux_request::{self, AuxPlan, Overrides}, cbs::{Draws, HostCapture},
    emotion_logic, emotion_similarity, gemini_transport::ReplyImage, host_port::HostPort, image_view,
    inputs::{array, effective_settings, truth, PreparationError, PreparationSnapshot},
    memory_http::Operation, preparation_effects::saved_text, prepare,
};
use super::request_triggers::RequestView;
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use risunest_ir::{provider::{OutputShape, ProviderOutput}, rng::OsEntropy, stage::StageError, Budget, Text};
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

pub(super) use super::aux_request::AttemptGuard as CheckImage;

enum Plan {
    Model(emotion_logic::Plan),
    Similarity(emotion_similarity::Plan),
    AwaitImage(Box<image_view::Claim>),
    Image(Result<image_view::Request, PreparationError>),
}

// A returned model failure uses the page's error response. A thrown request or embedding
// failure propagates through Send after the primary reply has been acknowledged.
#[derive(Debug)]
pub(super) enum Failure {
    Returned(String),
    Thrown(StageError),
    Image(StageError),
}

impl From<StageError> for Failure {
    fn from(error: StageError) -> Self { Self::Thrown(error) }
}

impl From<risunest_ir::Error> for Failure {
    fn from(error: risunest_ir::Error) -> Self { Self::Thrown(error.into()) }
}

/// The request of an emotion or image view, or of IGP. Each selects among the models its page reported for it.
pub(super) fn request_plan(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value, user_agent: &str)
    -> Result<AuxPlan, PreparationError> {
    aux_request::screen_request(snapshot, db)?;
    let host = snapshot.host.as_ref().map(HostCapture::for_views);
    aux_request::resolve(mode, overrides, snapshot, db, host.as_ref(), user_agent)
}

/// The text of `{ type: 'success' }`. These requests take neither a plugin's stream nor several choices.
pub(super) fn answer_text(output: &ProviderOutput) -> Option<&Text> {
    match output.texts.as_slice() {
        [text] if output.shape == OutputShape::Text => Some(text),
        _ => None,
    }
}

pub(super) fn image_enabled(character: &Value) -> bool {
    character["viewScreen"] == "imggen" && !truth(&character["inlayViewScreen"])
}

fn active(snapshot: &PreparationSnapshot) -> bool {
    let character = &snapshot.history.character;
    character["viewScreen"] == "emotion" && !truth(&character["inlayViewScreen"])
}

fn plan(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str) -> Result<Plan, PreparationError> {
    if db["emotionProcesser"] == "embedding" {
        Ok(Plan::Similarity(emotion_similarity::screen(db)))
    } else {
        emotion_logic::screen(snapshot, db, user_agent).map(Plan::Model)
    }
}

pub(super) fn admit(snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    if active(snapshot) { plan(snapshot, db, "")?; }
    if image_enabled(&snapshot.history.character) { image_view::screen(snapshot, db, "", String::new())?; }
    Ok(())
}

pub(super) struct Pending {
    plan: Result<Plan, PreparationError>,
    names: Vec<String>,
    result: Vec<u16>,
    /// The host capture of the send, while the request still has a schema to render.
    host: Option<HostCapture>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending").field("names", &self.names.len()).finish_non_exhaustive()
    }
}

impl Pending {
    pub(super) fn capture(snapshot: &PreparationSnapshot, result: &Text, renamed: Option<&Text>, user_agent: &str, budget: &Budget) -> Option<Box<Self>> {
        if image_enabled(&snapshot.history.character) {
            let claim = image_view::Claim::capture(snapshot, user_agent, renamed);
            return Some(Box::new(Self { plan: Ok(Plan::AwaitImage(Box::new(claim))), names: Vec::new(), result: Vec::new(), host: None }));
        }
        if !active(snapshot) { return None; }
        let mut names = Vec::new();
        let plan = effective_settings(snapshot).and_then(|db| {
            for image in array(&snapshot.history.character["emotionImages"]) {
                let name = prepare::stored_scalar(&image[0], budget).and_then(|value| value.stored_text(budget))
                    .map_err(|_| PreparationError::Invalid("emotionImages".into()))?;
                names.push(name.as_ref().map(saved_text).unwrap_or_default());
            }
            let mut plan = plan(snapshot, &db, user_agent)?;
            if let (Plan::Model(model), Some(name)) = (&mut plan, renamed) {
                model.set_character_name(name, budget)?;
            }
            Ok(plan)
        });
        let mut pending = Box::new(Self { plan, names, result: result.units().collect(), host: None });
        if pending.reads_conversation() { pending.host = snapshot.host.clone(); }
        Some(pending)
    }

    fn request(&mut self) -> Option<&mut AuxPlan> {
        match &mut self.plan {
            Ok(Plan::Model(model)) => Some(model.aux_mut()),
            Ok(Plan::Image(Ok(request))) => request.aux_mut(),
            _ => None,
        }
    }

    /// Whether the request reads the conversation its reply ended.
    pub(super) fn reads_conversation(&mut self) -> bool { self.request().is_some_and(|request| request.reads_conversation()) }

    /// Reads it from `snapshot`, which holds the complete conversation as it now stands.
    pub(super) fn capture_conversation(&mut self, snapshot: Result<PreparationSnapshot, PreparationError>, budget: &Budget) {
        let host = self.host.take();
        let captured = snapshot.and_then(|mut snapshot| {
            snapshot.host = host;
            self.request().map_or(Ok(()), |request| request.capture_conversation(&snapshot, &Draws::Fresh, RequestView::default(), budget))?;
            snapshot.history.detach(budget).map_err(|_| PreparationError::Invalid("history-gap".into()))
        });
        if let Err(error) = captured {
            self.plan = if self.image() { Ok(Plan::Image(Err(error))) } else { Err(error) };
        }
    }

    pub(super) fn image(&self) -> bool { matches!(self.plan, Ok(Plan::AwaitImage(_) | Plan::Image(_))) }

    pub(super) fn set_image_chat(&mut self, snapshot: &mut PreparationSnapshot, chat: String, settings: &str) -> bool {
        let Ok(Plan::AwaitImage(claim)) = &mut self.plan else { return false; };
        let Some(request) = claim.prepare(snapshot, chat, settings) else { return false; };
        self.plan = Ok(Plan::Image(request));
        if self.reads_conversation() { self.host = snapshot.host.clone(); }
        true
    }

    pub(super) fn set_image_check(&mut self, check: CheckImage) {
        if let Ok(Plan::Image(Ok(request))) = &mut self.plan { request.set_guard(check); }
    }

    /// Whether the page answers part of this view: MiniLM vectors, or a plugin its request uses.
    pub(super) fn page_calls(&self) -> bool {
        match &self.plan {
            Ok(Plan::Model(model)) => model.page_calls(),
            Ok(Plan::Similarity(search)) => search.local_embedding(),
            Ok(Plan::AwaitImage(claim)) => claim.page_calls(),
            Ok(Plan::Image(_)) | Err(_) => false,
        }
    }

    pub(super) fn embedding(&self) -> bool { matches!(self.plan, Ok(Plan::Similarity(_))) }

    pub(super) fn local_embedding(&self) -> bool {
        matches!(&self.plan, Ok(Plan::Similarity(plan)) if plan.local_embedding())
    }

    pub(super) async fn run(mut self: Box<Self>, recent: &[String], operation: &Operation, cache: NativeCache, port: Option<&HostPort>)
        -> Result<Outcome, Failure> {
        operation.budget().check()?;
        let result = Text::from_units(&self.result, operation.budget())?;
        let plugins = || port.map(|port| Arc::new(port.follow_up()));
        let recent = if recent.len() > 4 { &recent[1..] } else { recent };
        let name = match &mut self.plan {
            Ok(Plan::AwaitImage(_)) => return Ok(Outcome::cancelled()),
            Ok(Plan::Image(request)) => {
                let request = request.as_mut().map_err(|error| Failure::Image(match error {
                    PreparationError::Unsupported(field) => StageError::Unsupported(field.clone().into()),
                    _ => StageError::Invalid("image-prompt".into()),
                }))?;
                let image = request.run(operation, plugins()).await.map_err(|error| match error {
                    Failure::Thrown(cause) => Failure::Image(cause),
                    error => error,
                })?;
                let images = request.aux_mut().map(|aux| aux.take_images()).unwrap_or_default();
                return Ok(Outcome { image: Some(image), images, ..Outcome::default() });
            }
            Ok(Plan::Model(model)) => model.run(&result, &self.names, recent, &mut OsEntropy, operation, plugins()).await,
            Ok(Plan::Similarity(search)) => search.run(&result, &self.names, recent, operation, cache, port).await.map_err(Failure::Thrown),
            Err(PreparationError::Unsupported(field)) => Err(StageError::Unsupported(field.clone().into()).into()),
            Err(_) => Err(StageError::Invalid("emotion".into()).into()),
        }?;
        let images = match &mut self.plan { Ok(Plan::Model(model)) => model.aux_mut().take_images(), _ => Vec::new() };
        Ok(Outcome { name, images, ..Outcome::default() })
    }
}

#[derive(Default, Debug, Serialize)]
pub(crate) struct Outcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image: Option<image_view::Image>,
    /// What the page stores: the images of the model's own reply.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) images: Vec<ReplyImage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) thrown: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cancelled: bool,
}

impl Outcome {
    pub(super) fn cancelled() -> Self { Self { cancelled: true, ..Self::default() } }

    pub(super) fn finish(result: Result<Self, Failure>) -> Self {
        let (label, cause) = match result {
            Ok(outcome) => return outcome,
            Err(Failure::Returned(message)) => return Self { error: Some(message), ..Self::default() },
            Err(Failure::Thrown(cause)) => ("Emotion", cause),
            Err(Failure::Image(cause)) => ("Image prompt", cause),
        };
        let message = match cause {
            StageError::Cancelled => return Self::cancelled(),
            StageError::Host(message) => String::from_utf16_lossy(&message),
            StageError::Invalid(field) | StageError::History(field) | StageError::Unsupported(field) | StageError::Limit(field) =>
                format!("{label} processing failed ({field})"),
            _ => format!("{label} processing failed"),
        };
        Self { error: Some(message), thrown: true, ..Self::default() }
    }
}
