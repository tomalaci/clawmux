//! Claude session IDs: random (version 4) UUIDs in their hyphenated form.

use std::io::Read;

use anyhow::{Result, anyhow, bail};

/// A new random session ID.
pub fn new() -> Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| anyhow!("no random bytes for a session ID: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    Ok(format(&bytes))
}

fn format(bytes: &[u8; 16]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// A session ID as given (any case, with or without hyphens), in the
/// lower-case hyphenated form Claude uses for its file names.
pub fn parse(id: &str) -> Result<String> {
    let hex: String = id.trim().chars().filter(|&c| c != '-').collect();
    let hyphens_ok = !id.contains('-') || {
        let parts: Vec<usize> = id.trim().split('-').map(str::len).collect();
        parts == [8, 4, 4, 4, 12]
    };
    if hex.len() != 32 || !hyphens_ok || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("not a session ID (a UUID): {id:?}");
    }
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    Ok(format(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_version_4() {
        let a = new().unwrap();
        assert_eq!(parse(&a).unwrap(), a);
        assert_eq!(&a[14..15], "4");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"), "{a}");
        assert_ne!(a, new().unwrap());
    }

    #[test]
    fn parses_the_usual_forms() {
        let want = "8cfca3b1-1884-4398-9b57-d8b7acf5a921";
        assert_eq!(parse(want).unwrap(), want);
        assert_eq!(parse("8CFCA3B1-1884-4398-9B57-D8B7ACF5A921").unwrap(), want);
        assert_eq!(parse("8cfca3b1188443989b57d8b7acf5a921").unwrap(), want);
        assert!(parse("8cfca3b1-1884-4398-9b57-d8b7acf5a92").is_err());
        assert!(parse("8cfca3b11884-4398-9b57-d8b7acf5a9210").is_err());
        assert!(parse("zzzzzzzz-1884-4398-9b57-d8b7acf5a921").is_err());
        assert!(parse("../../etc/passwd").is_err());
    }
}
