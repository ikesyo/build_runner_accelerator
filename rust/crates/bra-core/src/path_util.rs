use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Canonical paths cross the Rust/Dart boundary. Dart rejects Windows verbatim
/// prefixes, so preserve symlink resolution with ordinary DOS/UNC spellings.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    #[cfg(windows)]
    let path = dart_windows_path(path);
    Ok(path)
}

#[cfg(windows)]
fn dart_windows_path(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    let mut ordinary = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut value = OsString::from(r"\\");
            value.push(server);
            value.push(r"\");
            value.push(share);
            value
        }
        _ => return path,
    };
    ordinary.push(components.as_path().as_os_str());
    PathBuf::from(ordinary)
}

pub fn resolve_uri(base: &Path, uri: &str) -> PathBuf {
    let decoded = percent_decode(uri);
    let path = match decoded.strip_prefix("file://") {
        // A file URI's /C:/ path is not a Windows filesystem path. Leaving the
        // slash in place makes dependency configuration reads fail with OS 123.
        Some(path) if cfg!(windows) => windows_file_uri_path(path),
        Some(path) => path,
        None => &decoded,
    };
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn windows_file_uri_path(path: &str) -> &str {
    path.strip_prefix('/')
        .filter(|rest| {
            let bytes = rest.as_bytes();
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        })
        .unwrap_or(path)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn percent_decode_strict(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_digit(*bytes.get(index + 1)?)?;
            let low = hex_digit(*bytes.get(index + 2)?)?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
        {
            result.push(high * 16 + low);
            index += 3;
            continue;
        }
        result.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::path::PathBuf;

    #[cfg(windows)]
    #[test]
    fn dart_paths_remove_only_dos_and_unc_verbatim_prefixes() {
        for (native, dart) in [
            (
                r"\\?\C:\package space\worker.dart",
                r"C:\package space\worker.dart",
            ),
            (
                r"\\?\UNC\server\share\worker.dart",
                r"\\server\share\worker.dart",
            ),
            (r"C:\package\worker.dart", r"C:\package\worker.dart"),
        ] {
            assert_eq!(
                super::dart_windows_path(PathBuf::from(native)),
                PathBuf::from(dart)
            );
        }
    }

    #[test]
    fn file_uri_windows_drive_prefix_is_not_part_of_the_path() {
        assert_eq!(
            super::windows_file_uri_path("/C:/pub-cache/pkg/"),
            "C:/pub-cache/pkg/"
        );
        assert_eq!(
            super::windows_file_uri_path("/d:/package space/"),
            "d:/package space/"
        );
        for path in ["/tmp/pkg/", "/", "/C", "C:/pkg/"] {
            assert_eq!(super::windows_file_uri_path(path), path);
        }
    }

    #[test]
    fn package_file_uris_resolve_to_native_absolute_paths() {
        let base = std::env::temp_dir();
        let expected = base.join("package space");
        let uri_path = expected
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        let uri = format!("file://{}{uri_path}", if cfg!(windows) { "/" } else { "" });
        assert_eq!(super::resolve_uri(&base, &uri), expected);
        assert_eq!(
            super::resolve_uri(&base, "relative%20package/"),
            base.join("relative package")
        );
    }
}
