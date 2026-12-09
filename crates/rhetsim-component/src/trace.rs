//! Trace handle for component authors.
//!
//! Components emit structured events through a handle tied to their kind.
//! The default backend uses `tracing`; tests and tooling can attach a
//! recording sink without changing the component.

use std::sync::Arc;

/// One structured trace event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEvent {
    /// Component kind (the tracing target).
    pub target: String,
    /// Event category, e.g. `mmio`, `irq`, `dma`.
    pub category: String,
    /// Human-readable message.
    pub message: String,
}

/// Receiver for trace events.
pub trait TraceSink: Send + Sync {
    /// Emit one event.
    fn emit(&self, event: TraceEvent);
}

/// Component-scoped trace handle.
#[derive(Clone)]
pub struct Trace {
    target: &'static str,
    sink: Option<Arc<dyn TraceSink>>,
}

impl Trace {
    /// Create a handle backed by `tracing`.
    pub fn new(target: &'static str) -> Self {
        Self { target, sink: None }
    }

    /// Create a handle that forwards to a recording sink.
    pub fn with_sink(target: &'static str, sink: Arc<dyn TraceSink>) -> Self {
        Self {
            target,
            sink: Some(sink),
        }
    }

    /// Whether trace emission is active.
    pub fn enabled(&self) -> bool {
        self.sink.is_some() || tracing::level_enabled!(tracing::Level::TRACE)
    }

    /// Emit one event.
    pub fn event(&self, category: &str, message: impl Into<String>) {
        let message = message.into();
        if let Some(sink) = &self.sink {
            sink.emit(TraceEvent {
                target: self.target.to_string(),
                category: category.to_string(),
                message,
            });
        } else if tracing::level_enabled!(tracing::Level::TRACE) {
            tracing::trace!(target: "rhetsim.component", kind = self.target, category, "{message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recording {
        events: Mutex<Vec<TraceEvent>>,
    }

    impl TraceSink for Recording {
        fn emit(&self, event: TraceEvent) {
            self.events.lock().expect("events").push(event);
        }
    }

    #[test]
    fn sink_receives_structured_events() {
        let sink = Arc::new(Recording::default());
        let trace = Trace::with_sink("test-uart", sink.clone());
        assert!(trace.enabled());
        trace.event("mmio", "write THR 0x41");
        let events = sink.events.lock().expect("events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].target, "test-uart");
        assert_eq!(events[0].category, "mmio");
        assert_eq!(events[0].message, "write THR 0x41");
    }
}
