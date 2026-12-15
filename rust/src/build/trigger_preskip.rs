use crate::builder::{BuilderKind, BuilderTrigger};
use crate::plan::BuildSpec;
use crate::protocol::BuildResult;
use crate::workspace::Workspace;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

pub(super) fn trigger_preskip_disabled() -> bool {
    std::env::var("BUILD_RUNNER_ACCELERATOR_TRIGGER_FILTER").is_ok_and(|value| value == "0")
}

/// Whether a trigger-gated normal action provably cannot fire any configured
/// stock build trigger (`import` or `annotation`). Any doubt — non-normal or
/// shared-part builder, disabled trigger option, empty or unknown triggers,
/// virtual/unreadable/non-UTF-8 input, `part` presence with annotation
/// triggers, escaped/interpolated/adjacent/unterminated import URIs, or
/// unterminated comments — keeps the action for the Dart worker.
pub(super) fn trigger_preskip_skips(
    workspace: &Workspace,
    overlay: &BTreeMap<String, Arc<[u8]>>,
    spec: &BuildSpec,
) -> bool {
    let builder = spec.instance.builder.as_ref();
    if builder.kind != BuilderKind::Normal
        || builder.adds_to_library
        || !spec.instance.runs_only_if_triggered()
        || builder.triggers.is_empty()
        || !all_supported_trigger_kinds(&builder.triggers)
        || crate::placeholders::is_placeholder_asset(&spec.input)
    {
        return false;
    }
    let disk_bytes;
    let bytes = match overlay.get(&spec.input) {
        Some(bytes) => bytes.as_ref(),
        None => {
            disk_bytes = match workspace.read_asset_or_cache_shared(&spec.input) {
                Ok(bytes) => bytes,
                Err(_) => return false,
            };
            disk_bytes.as_slice()
        }
    };
    let Ok(source) = std::str::from_utf8(bytes) else {
        return false;
    };
    trigger_preskip_proves_untriggered(source, &builder.triggers)
}

fn all_supported_trigger_kinds(triggers: &[BuilderTrigger]) -> bool {
    triggers
        .iter()
        .all(|trigger| matches!(trigger.kind.as_str(), "import" | "annotation"))
}

/// Pure source-level proof that none of `triggers` can fire on `source`.
/// Returns `true` only when every trigger is provably unable to fire; returns
/// `false` on any match, ambiguity, empty trigger list, or unknown trigger kind.
pub(super) fn trigger_preskip_proves_untriggered(
    source: &str,
    triggers: &[BuilderTrigger],
) -> bool {
    if triggers.is_empty() || !all_supported_trigger_kinds(triggers) {
        return false;
    }
    let mut has_annotation = false;
    let mut has_import = false;
    for trigger in triggers {
        match trigger.kind.as_str() {
            "annotation" => has_annotation = true,
            "import" => has_import = true,
            _ => return false,
        }
    }
    if has_annotation {
        // Annotation triggers also inspect readable `part` files and record
        // them in the action's input tracker. Absence of the `part` substring
        // proves no `part` directive exists, keeping recorded reads
        // primary-only and matching the Dart worker result.
        static PART_FINDER: OnceLock<memchr::memmem::Finder<'static>> = OnceLock::new();
        let part_finder = PART_FINDER.get_or_init(|| memchr::memmem::Finder::new(b"part"));
        if part_finder.find(source.as_bytes()).is_some() {
            return false;
        }
        for trigger in triggers {
            if trigger.kind != "annotation" {
                continue;
            }
            // For ordinary identifier names (no `.`), this is a single
            // substring check. Splitting on `.` also conservatively handles
            // dotted names that could be written with trivia around `.`.
            if trigger
                .value
                .split('.')
                .all(|segment| source.contains(segment))
            {
                return false;
            }
        }
    }
    if has_import && may_match_import_trigger(source, triggers) {
        return false;
    }
    true
}

fn may_match_import_trigger(source: &str, triggers: &[BuilderTrigger]) -> bool {
    static IMPORT_FINDER: OnceLock<memchr::memmem::Finder<'static>> = OnceLock::new();
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    // Bound total trivia scanning: comment-heavy sources with many `import`
    // occurrences in comments would otherwise rescan the comment suffix per
    // occurrence (quadratic). Exceeding the budget keeps the action, which
    // is always safe.
    let mut trivia_budget = len.saturating_mul(4).saturating_add(4096);
    while i + 6 <= len {
        if &bytes[i..i + 6] != b"import" {
            let finder = IMPORT_FINDER.get_or_init(|| memchr::memmem::Finder::new(b"import"));
            let Some(offset) = finder.find(&bytes[i..]) else {
                break;
            };
            i += offset;
        }
        if (i > 0 && is_ident_byte(bytes[i - 1])) || (i + 6 < len && is_ident_byte(bytes[i + 6])) {
            i += 1;
            continue;
        }
        let Some(after_trivia) = skip_trivia(bytes, i + 6) else {
            // Unterminated block comment — ambiguous; keep the action.
            return true;
        };
        match trivia_budget.checked_sub(after_trivia - (i + 6)) {
            Some(remaining) => trivia_budget = remaining,
            None => return true,
        }
        if !starts_string_literal(bytes, after_trivia) {
            // An identifier or end of input after `import` cannot be an
            // import directive (comment/string text, member name, ...). Any
            // other byte is unrecognized syntax: the analyzer's error
            // recovery (throwIfDiagnostics: false in the Dart evaluator) can
            // still produce a matching ImportDirective after separators the
            // scanner does not know (nonbreaking space, BOM, NUL, ...), so
            // fail closed and keep the action.
            if after_trivia < len && !is_ident_byte(bytes[after_trivia]) {
                return true;
            }
            i += 6;
            continue;
        }
        let Some((uri, after_literal)) = parse_string_literal(source, after_trivia) else {
            // Ambiguous (unterminated, escaped, or interpolated) — keep.
            return true;
        };
        let Some(after_literal_trivia) = skip_trivia(bytes, after_literal) else {
            // Unterminated block comment after literal — ambiguous; keep.
            return true;
        };
        match trivia_budget.checked_sub(after_literal_trivia - after_literal) {
            Some(remaining) => trivia_budget = remaining,
            None => return true,
        }
        if starts_string_literal(bytes, after_literal_trivia) {
            // Adjacent string literals (`import 'package:' 'foo/bar.dart';`) — ambiguous; keep.
            return true;
        }
        if after_literal_trivia < len
            && !is_ident_byte(bytes[after_literal_trivia])
            && bytes[after_literal_trivia] != b';'
        {
            // Unrecognized syntax between the URI literal and whatever
            // follows (e.g. an unknown separator before an adjacent literal
            // the analyzer's error recovery might still join) — keep.
            return true;
        }
        if uri.strip_prefix("package:").is_some_and(|rest| {
            triggers
                .iter()
                .any(|trigger| trigger.kind == "import" && trigger.value == rest)
        }) {
            return true;
        }
        // Advance only past the `import` keyword (not past the literal) so a
        // stray quote inside a preceding comment cannot swallow a real import
        // directive between that quote and a later quote.
        i += 6;
    }
    false
}

fn skip_trivia(bytes: &[u8], mut j: usize) -> Option<usize> {
    let len = bytes.len();
    loop {
        while j < len && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'/' {
            j += 2;
            while j < len && bytes[j] != b'\n' && bytes[j] != b'\r' {
                j += 1;
            }
            continue;
        }
        if j + 1 < len && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            let mut depth = 1usize;
            j += 2;
            while j + 1 < len && depth > 0 {
                if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            if depth > 0 {
                return None;
            }
            continue;
        }
        return Some(j);
    }
}

fn starts_string_literal(bytes: &[u8], j: usize) -> bool {
    let len = bytes.len();
    (j < len && (bytes[j] == b'\'' || bytes[j] == b'"'))
        || (j + 1 < len && bytes[j] == b'r' && (bytes[j + 1] == b'\'' || bytes[j + 1] == b'"'))
}

fn parse_string_literal(source: &str, mut j: usize) -> Option<(&str, usize)> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let is_raw =
        if j + 1 < len && bytes[j] == b'r' && (bytes[j + 1] == b'\'' || bytes[j + 1] == b'"') {
            j += 1;
            true
        } else {
            false
        };
    if j >= len || (bytes[j] != b'\'' && bytes[j] != b'"') {
        return None;
    }
    let quote = bytes[j];
    if j + 2 < len && bytes[j + 1] == quote && bytes[j + 2] == quote {
        // Triple-quoted literals get Dart multiline normalization (a
        // whitespace-only first line is stripped), which this scanner does
        // not reproduce; treat them as ambiguous and keep the action.
        return None;
    }
    let content_start = j + 1;
    let rest = &source[content_start..];
    let end = match rest.find([quote as char, '\n', '\r']) {
        Some(end) if rest.as_bytes()[end] == quote => end,
        _ => return None,
    };
    let content = &rest[..end];
    if !is_raw && (content.contains('\\') || content.contains('$')) {
        return None;
    }
    Some((content, content_start + end + 1))
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

pub(super) fn not_triggered_build_result(spec: &BuildSpec) -> BuildResult {
    bra_model::protocol::BuildResult::not_triggered(spec)
}
