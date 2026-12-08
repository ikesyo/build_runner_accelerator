//! Opt-in OTel bridge and frontend wall-clock interval tracing.
//! A bounded build buffer and one bounded export queue keep disk IO off builders.
//! OpenTelemetry dependencies are compiled out unless the `otel` feature is enabled.

#[cfg(feature = "otel")]
mod real;
#[cfg(not(feature = "otel"))]
mod stub;
pub mod wall;

#[cfg(feature = "otel")]
pub use real::*;
#[cfg(not(feature = "otel"))]
pub use stub::*;
