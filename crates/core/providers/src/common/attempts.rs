//! The retry arithmetic of the shared provider loop.

#[derive(Debug, Clone, Copy)]
pub struct AttemptRule {
    pub request_retrys: f64,
    pub half_on_overload: bool,
}

pub(crate) const DEFAULT_REQUEST_RETRYS: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Retry { wait_ms: u32 },
    Stop,
}

impl AttemptRule {
    /// Whether an open stream that reports an overload is requested again, after `retries` such requests.
    pub fn retries_overloaded_stream(self, retries: u32) -> bool {
        let limit = if self.request_retrys == f64::INFINITY { DEFAULT_REQUEST_RETRYS } else { self.request_retrys };
        self.half_on_overload && f64::from(retries) < limit * 2.0
    }

    /// The owner's next action after a retryable failure, while no output or effect has been offered.
    /// Waits apply between attempts. An exhausted overload completes without a further sleep.
    pub fn after_failure(self, tries: &mut f64, server_error: bool) -> Next {
        *tries += if server_error && self.half_on_overload { 0.5 } else { 1.0 };
        // NaN and positive infinity never stop the JS comparison. Use the normal default in that case.
        let limit = if self.request_retrys.is_nan() || self.request_retrys == f64::INFINITY {
            DEFAULT_REQUEST_RETRYS
        } else {
            self.request_retrys
        };
        if *tries > limit {
            Next::Stop
        } else {
            Next::Retry { wait_ms: if server_error { 1000 } else { 0 } }
        }
    }
}
