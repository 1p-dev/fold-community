//! Live count of open SSE streams, by endpoint.
//!
//! Shutdown bounds its connection drain (issue #49) and needs to say what it
//! cut when the window runs out. axum exposes no connection count, so each
//! SSE handler holds an [`OpenStream`] guard inside its stream: the count
//! rises when the stream is built and falls when the client goes away and
//! hyper drops the response body.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Streams open on `GET /events`.
pub static OPEN_EVENTS_STREAMS: AtomicUsize = AtomicUsize::new(0);
/// Streams open on the MCP SSE endpoint.
pub static OPEN_MCP_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// Guard that counts one open stream for as long as it lives.
pub struct OpenStream(&'static AtomicUsize);

impl OpenStream {
    pub fn track(gauge: &'static AtomicUsize) -> Self {
        gauge.fetch_add(1, Ordering::Relaxed);
        Self(gauge)
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Open stream counts as `(events, mcp)`.
pub fn open_streams() -> (usize, usize) {
    (
        OPEN_EVENTS_STREAMS.load(Ordering::Relaxed),
        OPEN_MCP_STREAMS.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_counts_while_alive() {
        static GAUGE: AtomicUsize = AtomicUsize::new(0);
        let a = OpenStream::track(&GAUGE);
        let b = OpenStream::track(&GAUGE);
        assert_eq!(GAUGE.load(Ordering::Relaxed), 2);
        drop(a);
        assert_eq!(GAUGE.load(Ordering::Relaxed), 1);
        drop(b);
        assert_eq!(GAUGE.load(Ordering::Relaxed), 0);
    }
}
