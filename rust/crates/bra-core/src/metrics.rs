use std::env;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetricsMode {
    Off,
    Summary,
    Full,
}

fn parse_mode(value: Option<&str>) -> MetricsMode {
    match value {
        Some("1") => MetricsMode::Full,
        Some("summary") => MetricsMode::Summary,
        _ => MetricsMode::Off,
    }
}

fn metrics_mode() -> MetricsMode {
    static MODE: OnceLock<MetricsMode> = OnceLock::new();
    *MODE.get_or_init(|| parse_mode(env::var("BUILD_RUNNER_ACCELERATOR_METRICS").ok().as_deref()))
}

pub fn summary_enabled() -> bool {
    metrics_mode() != MetricsMode::Off
}

pub fn full_enabled() -> bool {
    metrics_mode() == MetricsMode::Full
}

/// Enables the pre-worker plan diagnostics used to investigate unexpectedly
/// large action graphs. The plan-only mode implies metrics so one environment
/// variable is sufficient when reproducing a large workspace.
pub fn plan_metrics_enabled() -> bool {
    full_enabled() || plan_only_enabled()
}

pub fn plan_only_enabled() -> bool {
    env::var("BUILD_RUNNER_ACCELERATOR_PLAN_ONLY")
        .map(|value| value == "1")
        .unwrap_or(false)
}

#[macro_export]
macro_rules! define_counter_metrics {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $($field_vis:vis $field:ident $(=> $label:literal)?),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        $vis struct $name {
            $($field_vis $field: u64,)*
        }

        impl $name {
            $vis fn add(&mut self, other: Self) {
                $(self.$field += other.$field;)*
            }

            $vis fn append_kv(&self, out: &mut String, skip_field: Option<&str>) {
                use std::fmt::Write as _;
                $(
                    let key = $crate::metrics::define_counter_metrics!(@label $field $(, $label)?);
                    if skip_field != Some(key) {
                        let _ = write!(out, " {key}={}", self.$field);
                    }
                )*
            }
        }
    };
    (@label $field:ident, $label:literal) => { $label };
    (@label $field:ident) => { stringify!($field) };
}
pub use crate::define_counter_metrics;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_metrics_modes() {
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("SUMMARY"),
            Some("2"),
            Some("garbage"),
        ] {
            assert_eq!(parse_mode(value), MetricsMode::Off);
        }
        assert_eq!(parse_mode(Some("1")), MetricsMode::Full);
        assert_eq!(parse_mode(Some("summary")), MetricsMode::Summary);
    }
}
