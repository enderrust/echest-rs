//! What collectors produce: a metric reading or an event.

use std::borrow::Cow;

#[derive(Debug, Clone, PartialEq)]
pub enum Obs {
    // Cow: most collectors name their metric with a literal (no allocation),
    // but computed names (e.g. PSI resource/kind) still fit without a separate type.
    Metric { metric: Cow<'static, str>, value: Option<f64>, unit: &'static str, quality: &'static str, labels: String },
    Event { kind: String, source: &'static str, payload: String },
}
/// A good reading.
pub fn m(metric: impl Into<Cow<'static, str>>, value: f64, unit: &'static str) -> Obs {
    Obs::Metric { metric: metric.into(), value: Some(value), unit, quality: "ok", labels: String::new() }
}
/// Like `m`, with "k=v k=v" labels.
pub fn ml(metric: impl Into<Cow<'static, str>>, value: f64, unit: &'static str, labels: String) -> Obs {
    Obs::Metric { metric: metric.into(), value: Some(value), unit, quality: "ok", labels }
}
/// A reading that could not be taken. Stored, so a gap is never read as zero.
pub fn unavailable(metric: impl Into<Cow<'static, str>>) -> Obs {
    Obs::Metric { metric: metric.into(), value: None, unit: "", quality: "unavailable", labels: String::new() }
}
/// An event; the payload is cut at 512 characters.
pub fn ev(kind: &str, source: &'static str, payload: String) -> Obs {
    Obs::Event { kind: kind.into(), source, payload: payload.chars().take(512).collect() }
}
