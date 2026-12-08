use super::manifest::{BuilderManifestDefinition, BuilderManifestRuntime};
use super::model::{
    BuildTo, BuilderDefinition, BuilderExtension, BuilderKind, BuilderTrigger, InputMatch,
};
use bra_core::pattern::{capture_names, validate_capture_output};
use std::io;

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn invalid_suffix(value: &str) -> bool {
    value.is_empty()
        || value
            .chars()
            .any(|c| matches!(c, '*' | '?' | '{' | '}' | '[' | ']'))
}

fn invalid_path(value: &str) -> bool {
    invalid_suffix(value)
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains('|')
        || value.contains("..")
}

fn invalid_capture_path(value: &str) -> bool {
    value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains('|')
        || value.contains("..")
        || value.chars().any(|c| matches!(c, '*' | '?' | '[' | ']'))
}

pub(super) fn dynamic_builder_definition(
    entry: BuilderManifestDefinition,
) -> io::Result<BuilderDefinition> {
    validate_triggers(&entry.id, entry.kind, &entry.triggers)?;
    if entry.kind == BuilderKind::PostProcess {
        return post_process_definition(entry);
    }
    if entry.extensions.is_empty() {
        return Err(invalid_data(format!(
            "unsupported build extension metadata for {}",
            entry.id
        )));
    }
    let mut extensions = Vec::with_capacity(entry.extensions.len());
    for ext in entry.extensions {
        extensions.push(extension_definition(&entry.id, ext)?);
    }
    validate_shared_part_constraints(
        entry.adds_to_library,
        entry.build_to,
        entry.is_optional,
        &extensions,
    )?;
    validate_suffix_lists(
        &entry.id,
        &entry.required_input_suffixes,
        &entry.excluded_input_suffixes,
    )?;
    Ok(BuilderDefinition {
        adds_to_library: entry.adds_to_library,
        id: entry.id,
        kind: entry.kind,
        extensions,
        post_process_input_extensions: Vec::new(),
        build_to: entry.build_to,
        phase: entry.phase,
        is_optional: entry.is_optional,
        output_is_optional: entry.output_is_optional,
        required_input_suffixes: entry.required_input_suffixes,
        excluded_input_suffixes: entry.excluded_input_suffixes,
        applies_builder: entry.applies_builder,
        triggers: entry.triggers,
    })
}

fn post_process_definition(entry: BuilderManifestDefinition) -> io::Result<BuilderDefinition> {
    if entry.input_extensions.is_empty()
        || entry
            .input_extensions
            .iter()
            .any(|ext| !ext.starts_with('.') || invalid_suffix(ext))
        || !entry.extensions.is_empty()
    {
        return Err(invalid_data(format!(
            "unsupported post-process metadata for {}",
            entry.id
        )));
    }
    Ok(BuilderDefinition {
        adds_to_library: entry.adds_to_library,
        id: entry.id,
        kind: entry.kind,
        extensions: Vec::new(),
        post_process_input_extensions: entry.input_extensions,
        build_to: entry.build_to,
        phase: entry.phase,
        is_optional: false,
        output_is_optional: true,
        required_input_suffixes: Vec::new(),
        excluded_input_suffixes: Vec::new(),
        applies_builder: None,
        triggers: entry.triggers,
    })
}

/// Converts and validates one manifest extension entry: the input
/// match kind, the input path shape for that kind, and every output
/// suffix (including capture-template references).
fn extension_definition(
    builder_id: &str,
    ext: super::manifest::BuilderManifestExtension,
) -> io::Result<BuilderExtension> {
    let input_match = match ext.input_match.as_str() {
        "suffix" => InputMatch::Suffix,
        "exact" => InputMatch::Exact,
        "capture" => InputMatch::Capture,
        "all" => InputMatch::All,
        value => {
            return Err(invalid_data(format!(
                "unsupported input match for {builder_id}: {value}"
            )));
        }
    };
    let capture_group_names = if input_match == InputMatch::Capture {
        Some(capture_names(&ext.input_suffix).map_err(|error| {
            invalid_data(format!(
                "unsupported build extension metadata for {builder_id}: {error}"
            ))
        })?)
    } else {
        None
    };
    let invalid_input = match input_match {
        InputMatch::All => !ext.input_suffix.is_empty() || ext.input_anchored,
        InputMatch::Capture => invalid_capture_path(&ext.input_suffix),
        InputMatch::Exact => invalid_path(&ext.input_suffix),
        InputMatch::Suffix => invalid_suffix(&ext.input_suffix),
    };
    let invalid_output = ext.output_suffixes.iter().any(|suffix| match input_match {
        InputMatch::All | InputMatch::Suffix => invalid_suffix(suffix),
        InputMatch::Exact => invalid_path(suffix),
        InputMatch::Capture => {
            invalid_capture_path(suffix)
                || validate_capture_output(
                    capture_group_names.as_deref().unwrap_or_default(),
                    suffix,
                )
                .is_err()
        }
    });
    if invalid_input || invalid_output {
        return Err(invalid_data(format!(
            "unsupported build extension metadata for {builder_id}"
        )));
    }
    Ok(BuilderExtension {
        input_suffix: ext.input_suffix,
        input_match,
        input_is_anchored: ext.input_anchored,
        output_suffixes: ext.output_suffixes,
    })
}

fn validate_shared_part_constraints(
    adds_to_library: bool,
    build_to: BuildTo,
    is_optional: bool,
    extensions: &[BuilderExtension],
) -> io::Result<()> {
    if adds_to_library
        && (build_to != BuildTo::Source
            || is_optional
            || extensions
                .iter()
                .any(|ext| !ext.input_suffix.ends_with(".dart")))
    {
        return Err(invalid_data(
            "shared-part builders require non-optional Dart inputs and build_to: source",
        ));
    }
    Ok(())
}

fn validate_suffix_lists(
    builder_id: &str,
    required_input_suffixes: &[String],
    excluded_input_suffixes: &[String],
) -> io::Result<()> {
    if builder_id.is_empty()
        || required_input_suffixes
            .iter()
            .any(|s| invalid_suffix(s) || !s.starts_with('.'))
        || excluded_input_suffixes.iter().any(|s| {
            if s.contains("{{") {
                invalid_capture_path(s) || capture_names(s).is_err()
            } else {
                invalid_suffix(s)
            }
        })
    {
        return Err(invalid_data(format!(
            "unsupported build extension metadata for {builder_id}"
        )));
    }
    Ok(())
}

fn validate_triggers(
    builder_id: &str,
    kind: BuilderKind,
    triggers: &[BuilderTrigger],
) -> io::Result<()> {
    if kind == BuilderKind::PostProcess && !triggers.is_empty() {
        return Err(invalid_data(format!(
            "unsupported triggers for post-process builder: {builder_id}"
        )));
    }
    for trigger in triggers {
        let valid = match trigger.kind.as_str() {
            "import" => {
                let mut chars = trigger.value.chars();
                chars.next().is_some_and(|c| c.is_ascii_lowercase())
                    && chars.all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '/' | '.')
                    })
            }
            "annotation" => {
                let mut chars = trigger.value.chars();
                chars
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            }
            _ => false,
        };
        if !valid {
            return Err(invalid_data(format!(
                "unsupported trigger for {builder_id}: {} {}",
                trigger.kind, trigger.value
            )));
        }
    }
    Ok(())
}

type RuntimeMapping = (Option<Vec<BuilderExtension>>, Option<Vec<String>>);

pub(super) fn runtime_mapping_from_manifest(
    entry: &BuilderManifestDefinition,
    mapping: BuilderManifestRuntime,
) -> io::Result<RuntimeMapping> {
    let invalid =
        |msg: &str| invalid_data(format!("invalid runtime mapping for {}: {msg}", entry.id));
    let mut runtime_entry = entry.clone();
    runtime_entry.runtime_mapping = None;
    match entry.kind {
        BuilderKind::Normal => {
            if mapping.input_extensions.is_some() {
                return Err(invalid("normal builders cannot carry input_extensions"));
            }
            runtime_entry.extensions = mapping
                .extensions
                .ok_or_else(|| invalid("normal builders require extensions"))?;
            Ok((
                Some(dynamic_builder_definition(runtime_entry)?.extensions),
                None,
            ))
        }
        BuilderKind::PostProcess => {
            if mapping.extensions.is_some() {
                return Err(invalid("post-process builders cannot carry extensions"));
            }
            runtime_entry.extensions = Vec::new();
            runtime_entry.input_extensions = mapping
                .input_extensions
                .ok_or_else(|| invalid("post-process builders require input_extensions"))?;
            Ok((
                None,
                Some(dynamic_builder_definition(runtime_entry)?.post_process_input_extensions),
            ))
        }
    }
}
