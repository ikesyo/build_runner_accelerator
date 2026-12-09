use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root_manifest = manifest_dir.join("../../Cargo.toml");
    println!("cargo::rerun-if-changed={}", root_manifest.display());
    let contents = fs::read_to_string(&root_manifest)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", root_manifest.display()));
    let mut in_package = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_package = trimmed.strip_prefix("[package]").is_some_and(|rest| {
                let rest = rest.trim_start();
                rest.is_empty() || rest.starts_with('#')
            });
            continue;
        }
        if in_package
            && let Some(rest) = trimmed.strip_prefix("version")
            && let Some(rest) = rest.trim_start().strip_prefix('=')
        {
            let version = rest
                .trim_start()
                .strip_prefix('"')
                .and_then(|after_open| after_open.split_once('"'))
                .map(|(value, _)| value)
                .unwrap_or_else(|| {
                    panic!("invalid [package] version in {}", root_manifest.display())
                });
            assert!(
                !version.is_empty(),
                "empty [package] version in {}",
                root_manifest.display()
            );
            println!("cargo::rustc-env=BRA_ACCELERATOR_VERSION={version}");
            return;
        }
    }
    panic!("missing [package] version in {}", root_manifest.display());
}
