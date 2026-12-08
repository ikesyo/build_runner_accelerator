use bra_core::glob::{glob_literal_prefix, is_discoverable_file, matches_glob};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SourcePatterns {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PackageSources {
    pub targets: Vec<SourcePatterns>,
    pub public_assets: Option<Vec<String>>,
}

pub type AssetSources = BTreeMap<String, PackageSources>;

pub fn matches_asset_sources(sources: Option<&AssetSources>, package: &str, path: &str) -> bool {
    sources.is_none_or(|sources| {
        sources
            .get(package)
            .is_some_and(|sources| sources.matches(path))
    })
}

impl PackageSources {
    pub fn may_include_under(&self, prefix: &str) -> bool {
        let may_match = |pattern: &String| {
            let literal = glob_literal_prefix(pattern);
            literal.starts_with(prefix) || prefix.starts_with(literal)
        };
        self.public_assets
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(may_match))
            && self.targets.iter().any(|target| {
                target.include.iter().any(may_match)
                    && !target.exclude.iter().any(|pattern| {
                        matches!(pattern.as_str(), "**" | "**/*")
                            || pattern.strip_suffix("/**").is_some_and(|directory| {
                                let mut ancestor = prefix.trim_end_matches('/');
                                loop {
                                    if matches_glob(directory, ancestor) {
                                        return true;
                                    }
                                    let Some((parent, _)) = ancestor.rsplit_once('/') else {
                                        return false;
                                    };
                                    ancestor = parent;
                                }
                            })
                    })
            })
    }

    pub fn matches(&self, path: &str) -> bool {
        if !is_discoverable_file(path) {
            return false;
        }
        self.public_assets
            .as_ref()
            .is_none_or(|patterns| patterns.iter().any(|pattern| matches_glob(pattern, path)))
            && self.targets.iter().any(|target| {
                target
                    .include
                    .iter()
                    .any(|pattern| matches_glob(pattern, path))
                    && !target
                        .exclude
                        .iter()
                        .any(|pattern| matches_glob(pattern, path))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::PackageSources;

    #[test]
    fn watch_overlap_check_respects_subtree_exclusions() {
        let sources: PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["**"], "exclude": ["dep/**"]}],
            "public_assets": null,
        }))
        .unwrap();
        assert!(!sources.may_include_under("dep/"));
        assert!(!sources.may_include_under("dep/nested/"));
        assert!(sources.may_include_under("dependency/"));
        let public: PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["**"], "exclude": []}],
            "public_assets": ["lib/**"],
        }))
        .unwrap();
        assert!(!public.may_include_under("dep/"));
        assert!(public.may_include_under("lib/dep/"));
        assert!(public.matches("lib/.visible.txt"));
        assert!(!public.matches("lib/._ignored.txt"));
        let hidden: PackageSources = serde_json::from_value(serde_json::json!({
            "targets": [{"include": ["**"], "exclude": ["**/.dart_tool/**"]}],
            "public_assets": null,
        }))
        .unwrap();
        assert!(!hidden.may_include_under(".dart_tool/build/"));
        assert!(!hidden.may_include_under("dep/.dart_tool/build/"));
        assert!(hidden.may_include_under("lib/.visible/"));
    }
}
