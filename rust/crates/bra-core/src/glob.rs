use std::collections::BTreeMap;

pub fn lower_bound(values: &[String], target: &str) -> usize {
    let mut low = 0;
    let mut high = values.len();
    while low < high {
        let middle = low + (high - low) / 2;
        if values[middle].as_str() < target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    low
}

pub fn is_discoverable_file(path: &str) -> bool {
    !path
        .rsplit('/')
        .next()
        .is_some_and(|name| name.starts_with("._"))
}

pub fn matches_glob(pattern: &str, path: &str) -> bool {
    if !path.starts_with(glob_literal_prefix(pattern)) {
        return false;
    }
    if pattern
        .split('/')
        .any(|segment| segment != "**" && segment.contains("**"))
    {
        let (prefix, suffix) = pattern.split_once("**").expect("recursive wildcard");
        if !prefix.contains(['*', '?']) && !suffix.contains(['*', '?']) {
            return path.len() >= prefix.len() + suffix.len()
                && path.starts_with(prefix)
                && path.ends_with(suffix);
        }
        return matches_recursive_glob(pattern, path);
    }
    if pattern.contains('?') && path.chars().any(|character| character.len_utf16() > 1) {
        return matches_recursive_glob(pattern, path);
    }
    if !pattern.contains("**") {
        return matches_non_recursive_glob(pattern, path);
    }
    glob_segments(Some(pattern), Some(path))
}

fn matches_recursive_glob(pattern: &str, path: &str) -> bool {
    const STAR: u16 = b'*' as u16;
    const SLASH: u16 = b'/' as u16;
    const QUESTION: u16 = b'?' as u16;
    // Dart globs count UTF-16 units. Two rolling rows bound memory to path length.
    let pattern: Vec<_> = pattern.encode_utf16().collect();
    let path: Vec<_> = path.encode_utf16().collect();
    let mut previous = vec![false; path.len() + 1];
    let mut current = vec![false; path.len() + 1];
    previous[0] = true;
    let mut index = 0;
    while index < pattern.len() {
        current.fill(false);
        let token = pattern[index];
        if token == STAR {
            let recursive = pattern.get(index + 1) == Some(&STAR);
            let directory = recursive
                && (index == 0 || pattern[index - 1] == SLASH)
                && pattern.get(index + 2) == Some(&SLASH);
            if directory {
                let mut reachable = false;
                for end in 0..=path.len() {
                    reachable |= previous[end];
                    current[end] =
                        previous[end] || (end > 0 && path[end - 1] == SLASH && reachable);
                }
                index += 3;
            } else {
                current[0] = previous[0];
                for end in 1..=path.len() {
                    current[end] = previous[end]
                        || (current[end - 1] && (recursive || path[end - 1] != SLASH));
                }
                index += if recursive { 2 } else { 1 };
            }
        } else {
            for end in 1..=path.len() {
                current[end] = previous[end - 1]
                    && if token == QUESTION {
                        path[end - 1] != SLASH
                    } else {
                        token == path[end - 1]
                    };
            }
            index += 1;
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[path.len()]
}

pub fn glob_literal_prefix(pattern: &str) -> &str {
    let wildcard = pattern.find(['*', '?']).unwrap_or(pattern.len());
    &pattern[..wildcard]
}

/// Restrict logical asset keys to the package and literal glob prefix before
/// applying the glob or phase visibility rules. The ordered map is already
/// the current overlay/optional-output index; no cached view can become stale.
pub fn glob_candidates<'a, V>(
    assets: &'a BTreeMap<String, V>,
    package: &str,
    pattern: &str,
) -> impl Iterator<Item = &'a String> {
    let prefix = format!("{package}|{}", glob_literal_prefix(pattern));
    assets
        .range(prefix.clone()..)
        .map(|(asset, _)| asset)
        .take_while(move |asset| asset.starts_with(&prefix))
}

/// Matches a logical `package|path` asset id against a package and path glob.
pub fn asset_matches_glob(asset: &str, package: &str, pattern: &str) -> bool {
    asset.split_once('|').is_some_and(|(asset_package, path)| {
        asset_package == package && matches_glob(pattern, path)
    })
}

fn matches_non_recursive_glob(pattern: &str, path: &str) -> bool {
    let mut pattern_segments = pattern.split('/');
    let mut path_segments = path.split('/');
    loop {
        match (pattern_segments.next(), path_segments.next()) {
            (None, None) => return true,
            (Some(pattern), Some(path)) if segment_matches(pattern, path) => {}
            _ => return false,
        }
    }
}

fn next_segment(segments: &str) -> (&str, Option<&str>) {
    match segments.split_once('/') {
        Some((head, tail)) => (head, Some(tail)),
        None => (segments, None),
    }
}

fn glob_segments(pattern: Option<&str>, path: Option<&str>) -> bool {
    let Some(pattern_rest) = pattern else {
        return path.is_none();
    };
    let (pattern_head, pattern_tail) = next_segment(pattern_rest);
    if pattern_head == "**" {
        if glob_segments(pattern_tail, path) {
            return true;
        }
        if let Some(path_rest) = path {
            let (_, path_tail) = next_segment(path_rest);
            return glob_segments(pattern, path_tail);
        }
        return false;
    }
    let Some(path_rest) = path else {
        return false;
    };
    let (path_head, path_tail) = next_segment(path_rest);
    segment_matches(pattern_head, path_head) && glob_segments(pattern_tail, path_tail)
}

fn segment_matches(pattern: &str, value: &str) -> bool {
    if !pattern
        .as_bytes()
        .iter()
        .any(|byte| matches!(byte, b'*' | b'?'))
    {
        return pattern == value;
    }

    let mut pattern_index = 0;
    let mut value_index = 0;
    let mut star_pattern_index = None;
    let mut star_value_index = 0;

    while value_index < value.len() {
        let pattern_char = pattern[pattern_index..].chars().next();
        let value_char = value[value_index..]
            .chars()
            .next()
            .expect("value_index must be a character boundary");
        let mut matched = false;

        if let Some(pattern_char) = pattern_char {
            match pattern_char {
                '*' => {
                    star_pattern_index = Some(pattern_index + pattern_char.len_utf8());
                    star_value_index = value_index;
                    pattern_index += pattern_char.len_utf8();
                    matched = true;
                }
                '?' => {
                    pattern_index += pattern_char.len_utf8();
                    value_index += value_char.len_utf8();
                    matched = true;
                }
                character if character == value_char => {
                    pattern_index += pattern_char.len_utf8();
                    value_index += value_char.len_utf8();
                    matched = true;
                }
                _ => {}
            }
        }

        if matched {
            continue;
        }

        let Some(star_pattern_index) = star_pattern_index else {
            return false;
        };
        if star_value_index >= value.len() {
            return false;
        }
        let star_char = value[star_value_index..]
            .chars()
            .next()
            .expect("star_value_index must be a character boundary");
        star_value_index += star_char.len_utf8();
        value_index = star_value_index;
        pattern_index = star_pattern_index;
    }

    while let Some(pattern_char) = pattern[pattern_index..].chars().next() {
        if pattern_char != '*' {
            return false;
        }
        pattern_index += pattern_char.len_utf8();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{
        asset_matches_glob, glob_candidates, glob_literal_prefix, lower_bound, matches_glob,
    };
    use std::collections::BTreeMap;

    #[test]
    fn ordered_glob_candidates_preserve_exhaustive_results() {
        let mut assets = BTreeMap::from([
            ("app|lib/model.json.g.part".to_owned(), ()),
            ("app|lib/model_other.g.part".to_owned(), ()),
            ("app|lib/sub/model.json.g.part".to_owned(), ()),
            ("app|lib/modèle.json.g.part".to_owned(), ()),
            ("app|web/model.dart".to_owned(), ()),
            ("app2|lib/model.json.g.part".to_owned(), ()),
            ("other|lib/model.json.g.part".to_owned(), ()),
        ]);
        // Include an overlay update after a previous search: the range must
        // observe the current map rather than a separately cached index.
        for pattern in [
            "lib/model.*.g.part",
            "**/*.g.part",
            "lib/??*.g.part",
            "lib/modèle.*",
            "web/model.dart",
            "missing*",
        ] {
            for package in ["app", "app2", "other", "absent"] {
                let exhaustive = assets
                    .keys()
                    .filter(|asset| {
                        let (asset_package, path) = asset.split_once('|').unwrap();
                        asset_package == package && matches_glob(pattern, path)
                    })
                    .collect::<Vec<_>>();
                let indexed = glob_candidates(&assets, package, pattern)
                    .filter(|asset| matches_glob(pattern, asset.split_once('|').unwrap().1))
                    .collect::<Vec<_>>();
                assert_eq!(indexed, exhaustive, "{package}: {pattern}");
            }
        }
        let before = glob_candidates(&assets, "app", "lib/model.*.g.part").count();
        assets.insert("app|lib/model.second.g.part".to_owned(), ());
        assert_eq!(
            glob_candidates(&assets, "app", "lib/model.*.g.part").count(),
            before + 1
        );
        assets.remove("app|lib/model.json.g.part");
        assert_eq!(
            glob_candidates(&assets, "app", "lib/model.*.g.part").count(),
            before
        );
        assert_eq!(glob_candidates(&assets, "app", "**").count(), 5);
    }

    #[test]
    fn asset_matches_glob_checks_package_path_and_separator() {
        assert!(asset_matches_glob(
            "app|lib/src/model.dart",
            "app",
            "lib/**/*.dart"
        ));
        assert!(!asset_matches_glob(
            "other|lib/src/model.dart",
            "app",
            "lib/**/*.dart"
        ));
        assert!(!asset_matches_glob(
            "app|lib/src/model.txt",
            "app",
            "lib/**/*.dart"
        ));
        assert!(!asset_matches_glob("lib/src/model.dart", "app", "**"));
        assert!(asset_matches_glob("app|lib/a|b.dart", "app", "lib/*.dart"));
    }

    #[test]
    fn glob_supports_recursive_and_single_segment_wildcards() {
        assert!(matches_glob("lib/**.dart", "lib/src/model.dart"));
        assert!(matches_glob("lib/**.dart", "lib/model.dart"));
        assert!(!matches_glob("lib/**.dart", "lib/src/model.txt"));
        assert!(matches_glob("lib/**/a**.dart", "lib/a.dart"));
        assert!(matches_glob("lib/**/a**.dart", "lib/src/a/b.dart"));
        assert!(matches_glob("lib/**/a*b**.dart", "lib/aabb/c/ab.dart"));
        assert!(matches_glob("lib/a**/b.dart", "lib/abc/d/b.dart"));
        assert!(!matches_glob("lib/a**/b.dart", "lib/b.dart"));
        assert!(!matches_glob("lib/***/b.dart", "lib/b.dart"));
        assert!(!matches_glob("lib/?.dart", "lib/😀.dart"));
        assert!(matches_glob("lib/??.dart", "lib/😀.dart"));
        assert!(matches_glob("lib/**/*.dart", "lib/model.dart"));
        assert!(matches_glob("lib/**/*.dart", "lib/src/model.dart"));
        assert!(matches_glob("lib/*.dart", "lib/model.dart"));
        assert!(!matches_glob("lib/*.dart", "lib/src/model.dart"));
        assert!(matches_glob("lib/??.dart", "lib/ab.dart"));
        assert!(!matches_glob("lib/??.dart", "lib/a.dart"));
        assert!(matches_glob("lib/model_*.g.part", "lib/model_001.g.part"));
        assert!(matches_glob("lib/*.*.part", "lib/modèle.generated.part"));
        assert!(matches_glob("lib/*a*b*", "lib/aaabbb"));
        assert!(matches_glob("lib/*.dart", "lib/.dart"));
        assert!(!matches_glob("lib/model_*.g.part", "lib/model_001.g.dart"));
        assert!(matches_glob("lib/**/model.dart", "lib/src/deep/model.dart"));
        assert!(matches_glob("lib/**/model.dart", "lib/model.dart"));
        assert_eq!(glob_literal_prefix("lib/model_*.g.part"), "lib/model_");
        assert_eq!(glob_literal_prefix("**/*.dart"), "");

        let values = vec!["a|one".to_owned(), "b|two".to_owned(), "b|three".to_owned()];
        assert_eq!(lower_bound(&values, "a|one"), 0);
        assert_eq!(lower_bound(&values, "b|two"), 1);
        assert_eq!(lower_bound(&values, "c|none"), 3);
    }

    #[test]
    fn glob_segments_match_reference_split_semantics() {
        fn ref_glob_segments(pattern: &[&str], path: &[&str]) -> bool {
            if pattern.is_empty() {
                return path.is_empty();
            }
            if pattern[0] == "**" {
                return ref_glob_segments(&pattern[1..], path)
                    || (!path.is_empty() && ref_glob_segments(pattern, &path[1..]));
            }
            !path.is_empty()
                && super::segment_matches(pattern[0], path[0])
                && ref_glob_segments(&pattern[1..], &path[1..])
        }

        let patterns = [
            "",
            "/",
            "a/",
            "a//b",
            "**/",
            "**/**",
            "**/**/**",
            "**",
            "lib/**",
            "**/*.dart",
            "lib/**/*.dart",
            "**/a/",
            "/**/",
            "a/**/b",
            "a/**/**/b",
        ];
        let paths = [
            "",
            "/",
            "//",
            "a",
            "a/",
            "a/b",
            "a//b",
            "a/c/b",
            "lib",
            "lib/",
            "lib/a.dart",
            "lib/src/a.dart",
            "lib/src//a.dart",
            "model.dart",
            "x/a/",
            "/x/",
        ];
        for pattern in patterns {
            let pattern_segments: Vec<&str> = pattern.split('/').collect();
            for path in paths {
                let path_segments: Vec<&str> = path.split('/').collect();
                let expected = ref_glob_segments(&pattern_segments, &path_segments);
                assert_eq!(
                    super::glob_segments(Some(pattern), Some(path)),
                    expected,
                    "pattern={pattern:?} path={path:?}"
                );
            }
        }
        // Explicit edge checks via matches_glob.
        assert!(matches_glob("", ""));
        assert!(!matches_glob("", "/"));
        assert!(matches_glob("/", "/"));
        assert!(!matches_glob("/", ""));
        assert!(matches_glob("a/", "a/"));
        assert!(!matches_glob("a/", "a"));
        assert!(matches_glob("a//b", "a//b"));
        assert!(!matches_glob("a//b", "a/b"));
        assert!(matches_glob("**/", ""));
        assert!(matches_glob("**/", "/"));
        assert!(matches_glob("**/", "a/"));
        assert!(!matches_glob("**/", "a"));
        assert!(matches_glob("**/**", ""));
        assert!(matches_glob("**/**", "a/b/c"));
        assert!(matches_glob("**", ""));
        assert!(matches_glob("**", "a/b"));
        assert!(matches_glob("lib/**", "lib/"));
        assert!(matches_glob("lib/**", "lib/a/b"));
        assert!(!matches_glob("lib/**", "lib"));
        assert!(matches_glob("**/*.dart", "model.dart"));
        assert!(matches_glob("**/*.dart", "lib/model.dart"));
        assert!(matches_glob("lib/**/*.dart", "lib/model.dart"));
        assert!(matches_glob("lib/**/*.dart", "lib/src/model.dart"));
    }
}
