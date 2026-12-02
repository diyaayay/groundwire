//! `file://` URIs for local paths.
//!
//! Written by hand instead of adding the `url` crate: the bridge only needs to
//! turn an absolute Unix path into a URI and back. Windows drive paths are not
//! handled.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Build the `file://` URI for an absolute path, percent-encoding every byte that
/// is not safe to leave as is. A path containing a space or a `#` would otherwise
/// produce a URI the server parses as something else.
pub fn from_path(path: &Path) -> Result<String> {
    if !path.is_absolute() {
        bail!(
            "cannot build a file URI from the relative path {}",
            path.display()
        );
    }
    let text = path
        .to_str()
        .with_context(|| format!("path {} is not valid UTF-8", path.display()))?;

    let mut uri = String::from("file://");
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(char::from(byte));
            }
            // Writing to a String cannot fail.
            other => {
                let _ = write!(uri, "%{other:02X}");
            }
        }
    }
    Ok(uri)
}

/// The local path a `file://` URI points at, or `None` if it is not a well-formed
/// file URI.
pub fn to_path(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?.as_bytes();

    let mut decoded = Vec::with_capacity(encoded.len());
    let mut rest = encoded;
    while let Some((&byte, tail)) = rest.split_first() {
        if byte != b'%' {
            decoded.push(byte);
            rest = tail;
            continue;
        }
        let (high, low) = (hex_value(*tail.first()?)?, hex_value(*tail.get(1)?)?);
        decoded.push(high * 16 + low);
        rest = &tail[2..];
    }

    String::from_utf8(decoded).ok().map(PathBuf::from)
}

fn hex_value(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|v| u8::try_from(v).ok())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{from_path, to_path};

    #[test]
    fn plain_path_is_left_readable() {
        let uri = from_path(Path::new("/home/me/project/src/main.rs")).unwrap();
        assert_eq!(uri, "file:///home/me/project/src/main.rs");
    }

    #[test]
    fn unsafe_bytes_are_percent_encoded() {
        let uri = from_path(Path::new("/tmp/my project/c#/naïve.rs")).unwrap();
        assert_eq!(uri, "file:///tmp/my%20project/c%23/na%C3%AFve.rs");
    }

    #[test]
    fn round_trips_through_to_path() {
        let path = PathBuf::from("/tmp/my project/100% done/naïve file.rs");
        assert_eq!(to_path(&from_path(&path).unwrap()), Some(path));
    }

    #[test]
    fn relative_path_is_rejected() {
        let error = from_path(Path::new("src/main.rs")).unwrap_err().to_string();
        assert!(error.contains("relative path"), "{error}");
    }

    #[test]
    fn malformed_uris_are_rejected() {
        assert_eq!(to_path("https://example.com/a.rs"), None);
        assert_eq!(to_path("file:///tmp/bad%2"), None);
        assert_eq!(to_path("file:///tmp/bad%zz"), None);
        assert_eq!(to_path("file:///tmp/not-utf8-%FF"), None);
    }
}
