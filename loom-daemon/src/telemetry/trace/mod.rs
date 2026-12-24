//! Portable, content-free trace records. No exporter or task runs at construction.

mod context;
pub mod journal;
mod span;
pub mod store;

pub use context::{derived_hex, instant, SpanId, TraceContext, TraceId};
pub mod provenance;
/// Maximum string value length forwarded by the span attribute filter.
pub(crate) const MAX_ATTRIBUTE_VALUE_BYTES: usize = 256;

pub use span::{
    SpanEvent, SpanLink, SpanName, SpanRecord, SpanStatus, TraceAttributes, STATUS_MESSAGE,
};

#[cfg(test)]
mod tests;
