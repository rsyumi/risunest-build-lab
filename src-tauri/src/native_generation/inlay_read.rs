//! A history read either finishes under native admission, or returns to the page with no permits held.
use super::{
    host_port::{HostAnswer, HostCall, HostPort},
    inputs::PreparationSnapshot,
    memory_http::Operation,
    ollama_decode::Cancellation,
    owner::MAX_REQUEST_BYTES,
    preparation_owner::OwnerError,
};
use crate::native_media::{read_for_send, SendImageSettings, SendMedia};
use base64::{engine::general_purpose::STANDARD, Engine};
use risunest_ir::{stage::{HostReply, InlayAnswer, InlayMedia, InlayRead, StageError}, Budget, Text, Value};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use tauri::{AppHandle, Runtime};

pub(super) type Reader = Arc<dyn Fn(&str, bool, SendImageSettings, &Budget, Arc<AtomicBool>) -> Result<SendMedia, String> + Send + Sync>;

pub(super) fn reader<R: Runtime>(app: AppHandle<R>, maximum: usize) -> Reader {
    Arc::new(move |key, asset, settings, budget, cancel| read_for_send(&app, key, asset, settings, budget, cancel, maximum))
}

fn invalid() -> OwnerError { StageError::Invalid("inlay-reply".into()).into() }
fn limit() -> OwnerError { StageError::Limit("request-size-limit".into()).into() }

fn failed(message: &str, budget: &Budget) -> Result<InlayAnswer, OwnerError> {
    Ok(InlayAnswer::Failed { message: Text::from_str(message, budget)? })
}

// FileReader reads a Blob, whose type is lowercased printable ASCII.
fn data_url(mime: &str, bytes: &[u8], budget: &Budget, maximum: usize) -> Result<Text, OwnerError> {
    let mime = if mime.is_empty() || !mime.bytes().all(|byte| (32..=126).contains(&byte)) {
        "application/octet-stream"
    } else { mime };
    let size = base64::encoded_len(bytes.len(), true).and_then(|len| len.checked_add(mime.len() + "data:;base64,".len()))
        .filter(|len| *len <= maximum).ok_or_else(limit)?;
    // Held while the text is made. The text then charges the string itself.
    let charge = budget.reserve_owned(size)?;
    let mut data = String::with_capacity(size);
    data.push_str("data:");
    data.push_str(mime);
    data.make_ascii_lowercase();
    data.push_str(";base64,");
    STANDARD.encode_string(bytes, &mut data);
    drop(charge);
    Ok(Text::from_file(data, budget)?)
}

enum Read {
    Answer(InlayAnswer),
    Page(HostCall, Option<SendMedia>),
}

fn stored(media: SendMedia, budget: &Budget) -> Result<InlayAnswer, OwnerError> {
    let (mime, bytes, width, height) = match media {
        SendMedia::Stored { kind, mime, bytes, width, height } => match kind.as_str() {
            "asset" => return Ok(InlayAnswer::Image {
                data: data_url("image/png", &bytes, budget, MAX_REQUEST_BYTES)?, width: None, height: None,
            }),
            "signature" => {
                let text = String::from_utf8_lossy(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes));
                if text.len() > MAX_REQUEST_BYTES { return Err(limit()); }
                return Ok(InlayAnswer::Signature { text: Text::from_str(&text, budget)? });
            }
            "audio" | "video" => return Ok(InlayAnswer::Media {
                kind: if kind == "audio" { InlayMedia::Audio } else { InlayMedia::Video },
                data: data_url(&mime, &bytes, budget, MAX_REQUEST_BYTES)?,
            }),
            "image" => (mime, bytes, width, height),
            _ => return Ok(InlayAnswer::Missing),
        },
        SendMedia::Unsupported { mime, bytes, width, height } => (mime, bytes, width, height),
        SendMedia::Converted { bytes, width, height } => ("image/webp".into(), bytes, Some(width.into()), Some(height.into())),
        _ => return Err(invalid()),
    };
    Ok(InlayAnswer::Image {
        data: data_url(&mime, &bytes, budget, MAX_REQUEST_BYTES)?,
        width: width.map(|value| value as f64), height: height.map(|value| value as f64),
    })
}

fn read(request: InlayRead, reader: &Reader, settings: SendImageSettings, operation: &Operation, cancel: Arc<AtomicBool>) -> Result<Read, OwnerError> {
    let (text, asset) = match request {
        InlayRead::Inlay { id } => (id, false),
        InlayRead::AssetImage { path } => {
            if !path.as_unicode().is_some_and(|path| path.starts_with("assets/") && path.len() > "assets/".len()) {
                return Ok(Read::Page(HostCall::AssetImage(path), None));
            }
            (path, true)
        }
        _ => return Err(StageError::Invalid("host-request".into()).into()),
    };
    let budget = operation.budget();
    let Some(key) = text.as_unicode() else { return Ok(Read::Answer(InlayAnswer::Missing)) };
    if cancel.load(Ordering::Acquire) { return Err(StageError::Cancelled.into()); }
    let result = reader(key, asset, settings, budget, cancel);
    operation.check()?;
    Ok(match result {
        Ok(SendMedia::Missing) if asset => Read::Answer(failed(&format!("Missing asset: {key}"), budget)?),
        Ok(SendMedia::Missing) => Read::Answer(InlayAnswer::Missing),
        Ok(SendMedia::Caption) => Read::Page(HostCall::InlayCaption(text), None),
        Ok(media @ SendMedia::Unsupported { .. }) => Read::Page(HostCall::InlayImage(text), Some(media)),
        Ok(media) => Read::Answer(stored(media, budget)?),
        Err(message) if message == "request-size-limit" => return Err(limit()),
        Err(message) if message == "cancelled" => return Err(StageError::Cancelled.into()),
        Err(message) => Read::Answer(failed(&message, budget)?),
    })
}

// Dropping a preview or the owner future also interrupts hydration, even if the blocking task is still running.
struct CancelRead(Arc<AtomicBool>);
impl Drop for CancelRead {
    fn drop(&mut self) { self.0.store(true, Ordering::Release); }
}

async fn read_until_stop(request: InlayRead, reader: Reader, settings: SendImageSettings, operation: &Operation,
    stop: Option<&Cancellation>) -> Result<Option<Read>, OwnerError> {
    operation.check()?;
    if stop.is_some_and(Cancellation::is_cancelled) { return Ok(None); }
    let cancel = CancelRead(Arc::default());
    let flag = cancel.0.clone();
    let worker = operation.clone();
    let mut task = tokio::task::spawn_blocking(move || read(request, &reader, settings, &worker, flag));
    tokio::select! { biased;
        _ = operation.cancel().cancelled() => {}
        _ = async { if let Some(stop) = stop { stop.cancelled().await } }, if stop.is_some() => {}
        result = &mut task => return result.map_err(|_| OwnerError::Join)?.map(Some),
    }
    drop(cancel);
    let _ = task.await.map_err(|_| OwnerError::Join)?;
    operation.check()?;
    Ok(None)
}

/// The inlay as it is stored, as `getInlayAsset` returns it.
pub(super) async fn original(id: Text, reader: Option<&Reader>, operation: &Operation) -> Result<InlayAnswer, OwnerError> {
    let settings = SendImageSettings { quality: 100, still_frame: false, low_spec: false, image_input: true, original: true };
    let reader = reader.cloned().ok_or_else(invalid)?;
    match read_until_stop(InlayRead::Inlay { id }, reader, settings, operation, None).await? {
        Some(Read::Answer(answer)) => Ok(answer),
        _ => Err(invalid()),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn answer(request: InlayRead, snapshot: &PreparationSnapshot, image_input: bool, reader: Option<&Reader>,
    port: Option<&HostPort>, operation: &Operation, stop: Option<&Cancellation>, lost: Option<&(dyn Fn() + Send + Sync)>)
    -> Result<HostReply, OwnerError> {
    let settings = SendImageSettings {
        quality: snapshot.root["risunestInlayWebpQuality"].as_f64().unwrap_or(85.0).round().clamp(1.0, 100.0) as u8,
        still_frame: snapshot.root["risunestInlayAnimationStillFrame"] != false,
        low_spec: snapshot.host.as_ref().is_some_and(|host| host.low_spec),
        image_input,
        original: false,
    };
    let reader = reader.cloned().ok_or_else(invalid)?;
    let Some(read) = read_until_stop(request, reader, settings, operation, stop).await? else { return Ok(HostReply::Cancelled) };
    operation.check()?;
    let (call, fallback) = match read {
        Read::Answer(answer) => return Ok(HostReply::Inlay(answer)),
        Read::Page(call, fallback) => (call, fallback),
    };
    let budget = operation.budget();
    let caption = matches!(call, HostCall::InlayCaption(_));
    let gone = || {
        if let Some(lost) = lost { lost(); }
        OwnerError::Stage(StageError::Cancelled)
    };
    let port = port.ok_or_else(gone)?;
    let io = Cancellation::new();
    let pending = port.call(call, &io, budget);
    tokio::pin!(pending);
    let reply = tokio::select! { biased;
        _ = operation.cancel().cancelled() => { io.cancel(); pending.await; return Err(StageError::Cancelled.into()); }
        _ = async { if let Some(stop) = stop { stop.cancelled().await } }, if stop.is_some() => {
            io.cancel(); pending.await; return Ok(HostReply::Cancelled);
        }
        reply = &mut pending => reply,
    };
    operation.check()?;
    let answer = match reply {
        HostAnswer::Failed { message } => InlayAnswer::Failed { message },
        HostAnswer::Lost | HostAnswer::Cancelled => return Err(gone()),
        HostAnswer::Value(Value::Null) if caption || fallback.is_some() => InlayAnswer::Missing,
        HostAnswer::Value(Value::Text(text)) if caption => InlayAnswer::Caption { text },
        HostAnswer::Value(Value::Text(data)) if fallback.is_none() => InlayAnswer::Image { data, width: None, height: None },
        HostAnswer::Value(Value::Text(text)) if text.equals_ascii(b"stored") => {
            let media = fallback.ok_or_else(invalid)?;
            let budget = budget.clone();
            tokio::task::spawn_blocking(move || stored(media, &budget)).await.map_err(|_| OwnerError::Join)??
        }
        HostAnswer::Value(mut value) if fallback.is_some() => {
            let Some(Value::Text(data)) = value.take(b"data", budget)? else { return Err(invalid()) };
            let dimension = |key: &[u8]| match value.get(key, budget)? {
                Some(Value::Number(number)) => Ok(Some(*number)),
                None => Ok(None),
                _ => Err(invalid()),
            };
            InlayAnswer::Image { data, width: dimension(b"width")?, height: dimension(b"height")? }
        }
        HostAnswer::Limit | HostAnswer::RequestLimit => return Err(StageError::Limit("page-request".into()).into()),
        _ => return Err(invalid()),
    };
    Ok(HostReply::Inlay(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn send_inlay_stop_joins_a_pending_read_and_prevents_the_next_one() {
        use std::time::{Duration, Instant};
        let operation = super::super::preparation_owner::admit(Arc::new(())).unwrap();
        let stop = Cancellation::new();
        let started = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let reader: Reader = {
            let (started, finished) = (started.clone(), finished.clone());
            Arc::new(move |_, _, _, _, cancel| {
                started.notify_one();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !cancel.load(Ordering::Acquire) && Instant::now() < deadline { std::thread::yield_now(); }
                finished.store(cancel.load(Ordering::Acquire), Ordering::Release);
                Err("cancelled".into())
            })
        };
        let request = || InlayRead::Inlay { id: Text::from_str("remote", operation.budget()).unwrap() };
        let settings = SendImageSettings { quality: 85, still_frame: true, low_spec: false, image_input: true, original: false };
        let read = read_until_stop(request(), reader, settings, &operation, Some(&stop));
        let (result, ()) = tokio::join!(read, async { started.notified().await; stop.cancel(); });
        assert!(matches!(result, Ok(None)));
        assert!(finished.load(Ordering::Acquire));
        let unreachable: Reader = Arc::new(|_, _, _, _, _| panic!("read after Stop"));
        assert!(matches!(read_until_stop(request(), unreachable, settings, &operation, Some(&stop)).await, Ok(None)));
    }

    #[test]
    fn send_inlay_data_urls_signatures_and_request_limit() {
        // A file can be longer than a text may be.
        let limits = risunest_ir::Limits { max_text_units: 16, ..super::super::prepare::PREPARATION_LIMITS };
        let budget = Budget::new(limits, Arc::default()).unwrap();
        for (mime, expected) in [("image/PNG", "image/png"), ("", "application/octet-stream"),
            ("image/png;x=1", "image/png;x=1"), ("이미지", "application/octet-stream")] {
            let want = format!("data:{expected};base64,AQID");
            assert_eq!(data_url(mime, &[1,2,3], &budget, want.len()).unwrap().as_unicode(), Some(want.as_str()));
            assert!(matches!(data_url(mime, &[1,2,3], &budget, want.len() - 1), Err(OwnerError::Stage(StageError::Limit(_)))));
        }
        let signature = SendMedia::Stored {
            kind: "signature".into(), mime: String::new(), bytes: vec![0xef, 0xbb, 0xbf, b'x', 0xff], width: None, height: None,
        };
        let InlayAnswer::Signature { text } = stored(signature, &budget).unwrap() else { panic!("signature") };
        assert_eq!(text.as_unicode(), Some("x\u{fffd}"));
        let converted = SendMedia::Converted { bytes: vec![1, 2, 3], width: 7, height: 4 };
        let InlayAnswer::Image { data, width, height } = stored(converted, &budget).unwrap() else { panic!("webp") };
        assert_eq!((data.as_unicode(), width, height), (Some("data:image/webp;base64,AQID"), Some(7.0), Some(4.0)));
    }
}
