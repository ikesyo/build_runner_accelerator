use crate::builder::BuilderKind;
use crate::plan::BuildSpec;
use crate::protocol::BuildResult;
use std::collections::BTreeSet;
use std::fmt;

/// Typed error produced by shared build-result validation predicates.
///
/// Each variant carries the structured fields needed by callers to preserve
/// their existing error wording while sharing the underlying validation rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultValidationError {
    FailedStatus { worker_error: Option<String> },
    NotTriggeredNonNormal { builder_id: String },
    DeletedByNonPostProcess { deleted: Vec<String> },
    UnexpectedOutput { builder_id: String, asset: String },
    MissingSharedPartMetadata,
    UnexpectedSharedPartMetadata,
}

impl fmt::Display for ResultValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FailedStatus { worker_error } => {
                f.write_str(worker_error.as_deref().unwrap_or("Builder failed"))
            }
            Self::NotTriggeredNonNormal { builder_id } => {
                write!(
                    f,
                    "trigger skip is only supported for normal builders: {builder_id}"
                )
            }
            Self::DeletedByNonPostProcess { deleted } => {
                write!(
                    f,
                    "deletePrimaryInput is only supported for post-process builders: {}",
                    deleted.join(", ")
                )
            }
            Self::UnexpectedOutput { builder_id, asset } => {
                write!(f, "unexpected output from {builder_id}: {asset}")
            }
            Self::MissingSharedPartMetadata => {
                f.write_str("shared-part contribution metadata is missing")
            }
            Self::UnexpectedSharedPartMetadata => {
                f.write_str("unexpected shared-part contribution")
            }
        }
    }
}

impl std::error::Error for ResultValidationError {}

/// Validates that `result.status` is `"success"` or `"not_triggered"`, and
/// that `"not_triggered"` is only returned for `BuilderKind::Normal` builders.
pub fn validate_status(
    spec: &BuildSpec,
    result: &BuildResult,
) -> Result<(), ResultValidationError> {
    if result.status != "success" && result.status != "not_triggered" {
        return Err(ResultValidationError::FailedStatus {
            worker_error: result.error.clone(),
        });
    }
    if result.status == "not_triggered" && spec.instance.builder.kind != BuilderKind::Normal {
        return Err(ResultValidationError::NotTriggeredNonNormal {
            builder_id: spec.instance.builder.id.clone(),
        });
    }
    Ok(())
}

/// Validates that non-empty `result.deleted` is only returned for
/// `BuilderKind::PostProcess` builders.
pub fn validate_deleted(
    spec: &BuildSpec,
    result: &BuildResult,
) -> Result<(), ResultValidationError> {
    if !result.deleted.is_empty() && spec.instance.builder.kind != BuilderKind::PostProcess {
        return Err(ResultValidationError::DeletedByNonPostProcess {
            deleted: result.deleted.clone(),
        });
    }
    Ok(())
}

/// Validates that a generated asset from a `BuilderKind::Normal` builder is
/// among `allowed` (the spec's declared outputs).
pub fn validate_allowed_output(
    spec: &BuildSpec,
    allowed: &BTreeSet<&str>,
    asset: &str,
) -> Result<(), ResultValidationError> {
    if spec.instance.builder.kind == BuilderKind::Normal && !allowed.contains(asset) {
        return Err(ResultValidationError::UnexpectedOutput {
            builder_id: spec.instance.builder.id.clone(),
            asset: asset.to_owned(),
        });
    }
    Ok(())
}

/// Validates shared-part contribution metadata against the builder's
/// `adds_to_library` setting and `result.status`.
pub fn validate_shared_part_metadata(
    spec: &BuildSpec,
    result: &BuildResult,
) -> Result<(), ResultValidationError> {
    let adds_to_library = spec.instance.builder.adds_to_library;
    if adds_to_library && result.status == "success" && result.shared_part.is_none() {
        return Err(ResultValidationError::MissingSharedPartMetadata);
    }
    if !adds_to_library && result.shared_part.is_some() {
        return Err(ResultValidationError::UnexpectedSharedPartMetadata);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{BuildTo, BuilderDefinition, BuilderExtension, InputMatch};
    use crate::plan::{BuildAction, BuilderInstance};
    use crate::protocol::SharedPart;
    use std::sync::Arc;

    fn make_spec(
        id: &str,
        kind: BuilderKind,
        adds_to_library: bool,
        outputs: &[&str],
    ) -> BuildSpec {
        Arc::new(BuildAction {
            instance: Arc::new(BuilderInstance {
                builder: Arc::new(BuilderDefinition {
                    adds_to_library,
                    id: id.to_owned(),
                    kind,
                    extensions: vec![BuilderExtension {
                        input_suffix: ".txt".to_owned(),
                        input_match: InputMatch::Suffix,
                        input_is_anchored: false,
                        output_suffixes: vec![".out".to_owned()],
                    }],
                    post_process_input_extensions: Vec::new(),
                    build_to: BuildTo::Cache,
                    phase: 0,
                    is_optional: false,
                    output_is_optional: false,
                    required_input_suffixes: Vec::new(),
                    excluded_input_suffixes: Vec::new(),
                    applies_builder: None,
                    triggers: Vec::new(),
                }),
                target: "app:app".to_owned(),
                package: "app".to_owned(),
                is_root: true,
                phase: 0,
                instance_key: id.to_owned(),
                options: serde_json::Map::new(),
                part_directive_suffix: None,
                api_cutoff: false,
            }),
            input: "app|lib/input.txt".to_owned(),
            outputs: outputs.iter().map(|output| (*output).to_owned()).collect(),
        })
    }

    fn sample_shared_part() -> SharedPart {
        SharedPart {
            header: String::new(),
            imports: String::new(),
            source: "// part".to_owned(),
            original: String::new(),
            with_part: None,
            without_part: None,
        }
    }

    #[test]
    fn validate_status_accepts_success_and_normal_not_triggered() {
        let normal = make_spec("app:normal", BuilderKind::Normal, false, &[]);
        let post = make_spec("app:post", BuilderKind::PostProcess, false, &[]);

        assert_eq!(
            validate_status(&normal, &BuildResult::empty(&normal)),
            Ok(())
        );
        assert_eq!(
            validate_status(&normal, &BuildResult::not_triggered(&normal)),
            Ok(())
        );
        assert_eq!(validate_status(&post, &BuildResult::empty(&post)), Ok(()));
    }

    #[test]
    fn validate_status_rejects_invalid_status_and_post_process_not_triggered() {
        let normal = make_spec("app:normal", BuilderKind::Normal, false, &[]);
        let mut failed_no_msg = BuildResult::empty(&normal);
        failed_no_msg.status = "failed".to_owned();
        failed_no_msg.error = None;
        assert_eq!(
            validate_status(&normal, &failed_no_msg),
            Err(ResultValidationError::FailedStatus { worker_error: None })
        );

        let mut failed_with_msg = BuildResult::empty(&normal);
        failed_with_msg.status = "error".to_owned();
        failed_with_msg.error = Some("boom".to_owned());
        assert_eq!(
            validate_status(&normal, &failed_with_msg),
            Err(ResultValidationError::FailedStatus {
                worker_error: Some("boom".to_owned()),
            })
        );

        let post = make_spec("app:post", BuilderKind::PostProcess, false, &[]);
        let mut post_not_triggered = BuildResult::empty(&post);
        post_not_triggered.status = "not_triggered".to_owned();
        assert_eq!(
            validate_status(&post, &post_not_triggered),
            Err(ResultValidationError::NotTriggeredNonNormal {
                builder_id: "app:post".to_owned(),
            })
        );
    }

    #[test]
    fn validate_deleted_enforces_post_process_only() {
        let normal = make_spec("app:normal", BuilderKind::Normal, false, &[]);
        let post = make_spec("app:post", BuilderKind::PostProcess, false, &[]);

        assert_eq!(
            validate_deleted(&normal, &BuildResult::empty(&normal)),
            Ok(())
        );

        let mut normal_deleted = BuildResult::empty(&normal);
        normal_deleted.deleted = vec!["app|lib/a.txt".to_owned(), "app|lib/b.txt".to_owned()];
        assert_eq!(
            validate_deleted(&normal, &normal_deleted),
            Err(ResultValidationError::DeletedByNonPostProcess {
                deleted: vec!["app|lib/a.txt".to_owned(), "app|lib/b.txt".to_owned()],
            })
        );

        let mut post_deleted = BuildResult::empty(&post);
        post_deleted.deleted = vec!["app|lib/input.txt".to_owned()];
        assert_eq!(validate_deleted(&post, &post_deleted), Ok(()));
    }

    #[test]
    fn validate_allowed_output_enforces_normal_declared_outputs() {
        let normal = make_spec(
            "app:normal",
            BuilderKind::Normal,
            false,
            &["app|lib/input.out"],
        );
        let allowed = normal.outputs.iter().map(String::as_str).collect();
        assert_eq!(
            validate_allowed_output(&normal, &allowed, "app|lib/input.out"),
            Ok(())
        );
        assert_eq!(
            validate_allowed_output(&normal, &allowed, "app|lib/other.out"),
            Err(ResultValidationError::UnexpectedOutput {
                builder_id: "app:normal".to_owned(),
                asset: "app|lib/other.out".to_owned(),
            })
        );

        let post = make_spec("app:post", BuilderKind::PostProcess, false, &[]);
        let post_allowed = post.outputs.iter().map(String::as_str).collect();
        assert_eq!(
            validate_allowed_output(&post, &post_allowed, "app|lib/dynamic.out"),
            Ok(())
        );
    }

    #[test]
    fn validate_shared_part_metadata_enforces_library_contract() {
        let lib = make_spec("app:shared", BuilderKind::Normal, true, &[]);
        let non_lib = make_spec("app:normal", BuilderKind::Normal, false, &[]);

        // Missing on success -> error.
        assert_eq!(
            validate_shared_part_metadata(&lib, &BuildResult::empty(&lib)),
            Err(ResultValidationError::MissingSharedPartMetadata)
        );

        // Present on success -> ok.
        let mut with_part = BuildResult::empty(&lib);
        with_part.shared_part = Some(sample_shared_part());
        assert_eq!(validate_shared_part_metadata(&lib, &with_part), Ok(()));

        // Missing on non-success (`not_triggered` or `failed`) -> ok.
        assert_eq!(
            validate_shared_part_metadata(&lib, &BuildResult::not_triggered(&lib)),
            Ok(())
        );
        let mut failed_lib = BuildResult::empty(&lib);
        failed_lib.status = "failed".to_owned();
        assert_eq!(validate_shared_part_metadata(&lib, &failed_lib), Ok(()));

        // Non-library without shared_part -> ok.
        assert_eq!(
            validate_shared_part_metadata(&non_lib, &BuildResult::empty(&non_lib)),
            Ok(())
        );

        // Non-library with shared_part (even on failed status) -> error.
        let mut unexpected = BuildResult::empty(&non_lib);
        unexpected.status = "failed".to_owned();
        unexpected.shared_part = Some(sample_shared_part());
        assert_eq!(
            validate_shared_part_metadata(&non_lib, &unexpected),
            Err(ResultValidationError::UnexpectedSharedPartMetadata)
        );
    }
}
