use std::io::Write;

fn parse_cap(raw: Option<&str>, default: usize, ceiling: usize) -> (usize, Option<&'static str>) {
    let Some(raw) = raw else {
        return (default, None);
    };
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return (default, Some("expected positive decimal integer"));
    }
    match raw.parse::<usize>() {
        Ok(0) => (default, Some("expected positive decimal integer")),
        Ok(value) if value <= ceiling => (value, None),
        _ => (ceiling, Some("exceeds ceiling")),
    }
}

pub(crate) fn configured_cap(name: &str, default: usize, ceiling: usize) -> usize {
    let raw = std::env::var_os(name);
    let (cap, warning) = parse_cap(
        raw.as_deref().map(|s| s.to_str().unwrap_or("")),
        default,
        ceiling,
    );
    if let Some(reason) = warning {
        let _ = writeln!(std::io::stderr(), "{name}: {reason}, using {cap}");
    }
    cap
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decimal_caps() {
        for (raw, cap, warning) in [
            (None, 3, None),
            (Some(""), 3, Some("expected positive decimal integer")),
            (Some("0"), 3, Some("expected positive decimal integer")),
            (Some("x"), 3, Some("expected positive decimal integer")),
            (Some(" 4"), 3, Some("expected positive decimal integer")),
            (Some("04"), 4, None),
            (Some("8"), 8, None),
            (Some("9"), 8, Some("exceeds ceiling")),
            (
                Some("999999999999999999999999999999"),
                8,
                Some("exceeds ceiling"),
            ),
        ] {
            assert_eq!(parse_cap(raw, 3, 8), (cap, warning), "{raw:?}");
        }
    }
}
