use super::error::{cancelled, invalid_input, job_error};
use super::{JobControl, JobKind, NativeFileJobState, NativeJobError};
use crate::import_export_jobs::MAX_CONTENT_METADATA_BYTES;
use crate::persistent_store::{StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const RENDER_LEASE: Duration = Duration::from_secs(120);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    pub(super) page: u64,
    pub(super) character_name: String,
    pub(super) messages: Vec<String>,
    pub(super) start: usize,
    pub(super) total: usize,
}

#[derive(Deserialize)]
pub(crate) struct Reply {
    pub(super) page: u64,
    pub(super) html: Vec<String>,
}

// Keep the sole outstanding page out of status snapshots and recovery receipts.
pub(super) struct Exchange {
    page: u64,
    count: usize,
    request: Option<Page>,
    reply: Option<Vec<String>>,
    deadline: Instant,
}

pub(super) fn ensure_main(label: &str) -> Result<(), NativeJobError> {
    if label != "main" {
        return Err(NativeJobError::new("access-denied", "Chat export needs the main window"));
    }
    Ok(())
}

fn unavailable() -> StoreError {
    StoreError::Store { message: "Chat export renderer unavailable".into() }
}

pub(super) fn render(
    job: &JobControl,
    page: u64,
    character_name: &str,
    messages: &[String],
    start: usize,
    total: usize,
) -> StoreResult<Vec<String>> {
    if character_name.len() + messages.iter().map(String::len).sum::<usize>() > MAX_CONTENT_METADATA_BYTES {
        return Err(StoreError::Validation { message: "Chat export page exceeds the content limit".into() });
    }
    let mut wait = job.wait_state.lock().map_err(|_| unavailable())?;
    wait.chat_html = Some(Exchange {
        page,
        count: messages.len(),
        request: Some(Page {
            page,
            character_name: character_name.to_owned(),
            messages: messages.to_vec(),
            start,
            total,
        }),
        reply: None,
        deadline: Instant::now() + RENDER_LEASE,
    });
    job.wait_changed.notify_all();
    loop {
        let exchange = wait.chat_html.as_ref().ok_or_else(unavailable)?;
        let remaining = exchange.deadline.saturating_duration_since(Instant::now());
        if job.is_cancel_requested() || remaining.is_zero() || exchange.reply.is_some() {
            let exchange = wait.chat_html.take().ok_or_else(unavailable)?;
            if job.is_cancel_requested() {
                return Err(unavailable());
            }
            return exchange.reply.ok_or_else(unavailable);
        }
        wait = job.wait_changed.wait_timeout(wait, remaining).map_err(|_| unavailable())?.0;
    }
}

pub(super) fn next(
    state: &NativeFileJobState,
    job_id: &str,
    reply: Option<Reply>,
    renew_page: Option<u64>,
) -> Result<Option<Page>, NativeJobError> {
    let job = state.registry.lookup(job_id).map_err(job_error)?
        .ok_or_else(|| invalid_input("Unknown chat export"))?;
    if job.status_summary().kind != JobKind::ExportChatHtml {
        return Err(invalid_input("Expected an HTML chat export"));
    }
    let mut wait = job.wait_state.lock().map_err(|_| job_error("Chat export unavailable"))?;
    if job.is_cancel_requested() {
        return Err(cancelled("Chat export cancelled"));
    }
    if let Some(page) = renew_page {
        let exchange = wait.chat_html.as_mut().ok_or_else(|| invalid_input("No pending chat page"))?;
        let now = Instant::now();
        if reply.is_some() || page != exchange.page || exchange.request.is_some()
            || exchange.reply.is_some() || now >= exchange.deadline
        {
            return Err(invalid_input("Invalid chat page renewal"));
        }
        exchange.deadline = now + RENDER_LEASE;
        return Ok(None);
    }
    if let Some(reply) = reply {
        let exchange = wait.chat_html.as_mut().ok_or_else(|| invalid_input("No pending chat page"))?;
        if reply.page != exchange.page || exchange.request.is_some() || exchange.reply.is_some()
            || reply.html.len() != exchange.count || reply.html.iter().map(String::len).sum::<usize>() > MAX_CONTENT_METADATA_BYTES
            || Instant::now() >= exchange.deadline
        {
            return Err(invalid_input("Invalid chat page reply"));
        }
        exchange.reply = Some(reply.html);
        job.wait_changed.notify_all();
        // Usually the next page is ready immediately. Return control to status polling on slower reads.
        wait = job.wait_changed.wait_timeout_while(wait, Duration::from_millis(50), |wait| {
            !job.is_cancel_requested() && wait.chat_html.as_ref().is_none_or(|page| page.request.is_none())
        }).map_err(|_| job_error("Chat export unavailable"))?.0;
    }
    if job.is_cancel_requested() {
        return Err(cancelled("Chat export cancelled"));
    }
    let Some(exchange) = wait.chat_html.as_mut() else { return Ok(None) };
    let now = Instant::now();
    if now >= exchange.deadline {
        return Err(job_error("Chat export renderer timed out"));
    }
    if exchange.request.is_some() {
        exchange.deadline = now + RENDER_LEASE;
    }
    Ok(exchange.request.take())
}

#[cfg(test)]
#[test]
fn chat_html_job_rejects_renewals_after_renderer_timeout() {
    let directory = tempfile::TempDir::new().unwrap();
    let state = NativeFileJobState::initialize(directory.path().join("native-file-jobs"));
    let job = state.registry.create(JobKind::ExportChatHtml).unwrap();
    job.start(super::JobPhase::WritingExport).unwrap();
    let id = job.id();
    // A renderer can resume on either side of the worker removing an expired page.
    assert!(next(&state, &id, None, Some(1)).is_err(), "renewed a missing page");
    assert!(next(&state, &id, None, None).unwrap().is_none());
    job.wait_state.lock().unwrap().chat_html = Some(Exchange {
        page: 1,
        count: 1,
        request: None,
        reply: None,
        deadline: Instant::now(),
    });
    assert!(next(&state, &id, None, Some(1)).is_err(), "renewed an expired page");
}
