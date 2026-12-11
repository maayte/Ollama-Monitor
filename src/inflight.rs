//! Requests the proxy is still carrying.
//!
//! The feed only learns about a request when its final stats line arrives, which for a
//! long prompt can be minutes (a 55k-token prompt measured 232 s to first token). This
//! registry is the live view in between: one entry per inference request the proxy is
//! forwarding, updated from the response stream and read by the snapshot so both front
//! ends can show a row while it runs.
//!
//! Metadata only — path, model name, byte and chunk counts, timings. Never prompt or
//! response text, and nothing here is persisted.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};

/// A request still in flight, as the snapshot sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveRequest {
    pub id: u64,
    pub started_at: DateTime<Utc>,
    pub path: String,
    /// Known once the request body has been read (OpenAI-compatible) or the first stream
    /// chunk arrives (native); `None` on a native request until then.
    pub model_id: Option<String>,
    /// Streamed chunks so far. An approximation of generated tokens: the UI marks it `~`.
    pub gen_tokens: u64,
    /// Response bytes forwarded to the client so far.
    pub bytes: u64,
    /// Wall-clock time from request start to the first response byte, once seen. This is
    /// the live TTFT, with the same meaning as a completed record's.
    pub first_byte_sec: Option<f64>,
}

#[derive(Debug, Default)]
struct Inner {
    next_id: u64,
    /// Keyed by id, so iteration is registration order (oldest first).
    rows: BTreeMap<u64, ActiveRequest>,
}

/// The registry. Cheap to share; the lock is held only for map operations.
#[derive(Debug, Default)]
pub struct InFlight {
    inner: Mutex<Inner>,
}

impl InFlight {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a request. Dropping the returned handle unregisters it, so every exit path
    /// (completion, client abort, upstream error, proxy rejection) clears the row without
    /// bookkeeping.
    pub fn begin(self: &Arc<Self>, path: &str, started_at: DateTime<Utc>) -> ActiveRequestHandle {
        let mut inner = self.lock();
        inner.next_id += 1;
        let id = inner.next_id;
        inner.rows.insert(
            id,
            ActiveRequest {
                id,
                started_at,
                path: path.to_string(),
                model_id: None,
                gen_tokens: 0,
                bytes: 0,
                first_byte_sec: None,
            },
        );
        ActiveRequestHandle {
            registry: Arc::clone(self),
            id,
        }
    }

    /// Oldest first, so the rows don't reshuffle as they run.
    pub fn snapshot(&self) -> Vec<ActiveRequest> {
        self.lock().rows.values().cloned().collect()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A live request's handle. All updates are no-ops once the row is gone.
#[derive(Debug)]
pub struct ActiveRequestHandle {
    registry: Arc<InFlight>,
    id: u64,
}

impl ActiveRequestHandle {
    /// Record the model name once it's known. Later calls are ignored: the first name seen
    /// (the request body's, then the first stream chunk's) is the one the client asked for.
    pub fn set_model(&self, model: Option<&str>) {
        let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
            return;
        };
        let mut inner = self.registry.lock();
        if let Some(row) = inner.rows.get_mut(&self.id)
            && row.model_id.is_none()
        {
            row.model_id = Some(model.to_string());
        }
    }

    /// Push the stream counters. Called once per forwarded chunk; cheap enough at
    /// generation rates (tens per second).
    pub fn progress(&self, gen_tokens: u64, bytes: u64, first_byte_sec: Option<f64>) {
        let mut inner = self.registry.lock();
        if let Some(row) = inner.rows.get_mut(&self.id) {
            row.gen_tokens = gen_tokens;
            row.bytes = bytes;
            if row.first_byte_sec.is_none() {
                row.first_byte_sec = first_byte_sec;
            }
        }
    }
}

impl Drop for ActiveRequestHandle {
    fn drop(&mut self) {
        self.registry.lock().rows.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Arc<InFlight> {
        Arc::new(InFlight::new())
    }

    #[test]
    fn begin_lists_a_row_and_drop_removes_it() {
        let reg = registry();
        let handle = reg.begin("/api/chat", Utc::now());
        let rows = reg.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/api/chat");
        assert_eq!(rows[0].gen_tokens, 0);
        assert_eq!(rows[0].model_id, None);

        drop(handle);
        assert!(reg.snapshot().is_empty());
    }

    #[test]
    fn progress_and_model_land_on_the_row() {
        let reg = registry();
        let handle = reg.begin("/v1/chat/completions", Utc::now());
        handle.set_model(Some(" qwen3:14b "));
        handle.progress(42, 8192, Some(1.5));

        let rows = reg.snapshot();
        assert_eq!(rows[0].model_id.as_deref(), Some("qwen3:14b"));
        assert_eq!(rows[0].gen_tokens, 42);
        assert_eq!(rows[0].bytes, 8192);
        assert_eq!(rows[0].first_byte_sec, Some(1.5));
    }

    #[test]
    fn model_is_not_overwritten_and_first_byte_stays() {
        let reg = registry();
        let handle = reg.begin("/api/chat", Utc::now());
        handle.set_model(Some("first"));
        handle.set_model(Some("second"));
        handle.progress(1, 10, Some(0.25));
        handle.progress(2, 20, Some(99.0));

        let rows = reg.snapshot();
        assert_eq!(rows[0].model_id.as_deref(), Some("first"));
        assert_eq!(rows[0].first_byte_sec, Some(0.25));
        assert_eq!(rows[0].gen_tokens, 2);
    }

    #[test]
    fn empty_model_names_are_ignored() {
        let reg = registry();
        let handle = reg.begin("/api/chat", Utc::now());
        handle.set_model(Some("   "));
        handle.set_model(None);
        assert_eq!(reg.snapshot()[0].model_id, None);
    }

    #[test]
    fn rows_keep_registration_order_and_ids() {
        let reg = registry();
        let a = reg.begin("/api/chat", Utc::now());
        let _b = reg.begin("/api/generate", Utc::now());
        let rows = reg.snapshot();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].path, "/api/chat");
        assert_eq!(rows[1].path, "/api/generate");
        assert!(rows[0].id < rows[1].id);
        drop(a);
        assert_eq!(reg.snapshot().len(), 1);
    }

    #[test]
    fn concurrent_requests_are_independent() {
        let reg = registry();
        let first = reg.begin("/api/chat", Utc::now());
        let second = reg.begin("/v1/chat/completions", Utc::now());
        first.progress(10, 100, Some(0.1));
        second.progress(20, 200, Some(0.2));
        drop(second);

        let rows = reg.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].gen_tokens, 10);
        assert_eq!(rows[0].bytes, 100);
    }
}
