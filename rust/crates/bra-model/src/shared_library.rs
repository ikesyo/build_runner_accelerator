//! Shared-library domain values, independent of worker transport and graph IO.

/// Reusable, upstream-formatted contribution; also the complete persisted value.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SharedContribution {
    pub header: String,
    pub imports: String,
    pub source: String,
}

/// Valid only for the source version observed during the current transaction.
#[derive(Debug)]
pub struct SourceEditEvidence {
    pub original: String,
    pub with_part: Option<String>,
    pub without_part: Option<String>,
}

pub fn part_id(input: &str) -> Option<String> {
    let (package, path) = input.split_once('|')?;
    let stem = path.strip_suffix(".dart")?;
    if path.starts_with("_br_/") || path.starts_with("lib/_br_/") {
        return None;
    }
    Some(if let Some(rest) = stem.strip_prefix("lib/") {
        format!("{package}|lib/_br_/{rest}.part.dart")
    } else {
        format!("{package}|_br_/{stem}.part.dart")
    })
}
