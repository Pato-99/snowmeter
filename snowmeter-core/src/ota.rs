//! Over-the-air updates: the signed release manifest, version comparison, and the small
//! HTTP/URL helpers the firmware uses to download releases from GitHub.
//!
//! A release has two files: the app image `snowmeter.bin` and `snowmeter.manifest`, a text
//! file with `key=value` lines (see `tools/sign-release.sh`):
//!
//! ```text
//! format=1
//! version=0.2.0
//! size=745296
//! sha256=<64 hex digits>
//! signature=<128 hex digits, Ed25519 over `Manifest::signed_message`>
//! ```

use alloc::{format, string::String};

use ed25519_dalek::{Signature, VerifyingKey};

/// The manifest is small; anything larger is not ours.
pub const MAX_MANIFEST_LEN: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub size: u32,
    pub sha256: [u8; 32],
    pub signature: [u8; 64],
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let mut format = None;
        let (mut version, mut size, mut sha256, mut signature) = (None, None, None, None);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line.split_once('=').ok_or("manifest: line without '='")?;
            match key.trim() {
                "format" => format = Some(value.trim()),
                "version" => version = Some(value.trim()),
                "size" => size = Some(value.trim().parse::<u32>().map_err(|_| "manifest: bad size")?),
                "sha256" => sha256 = Some(parse_hex::<32>(value.trim()).ok_or("manifest: bad sha256")?),
                "signature" => signature = Some(parse_hex::<64>(value.trim()).ok_or("manifest: bad signature")?),
                _ => {} // newer optional fields
            }
        }
        if format != Some("1") {
            return Err("manifest: unsupported format");
        }
        let version = version.ok_or("manifest: no version")?;
        parse_version(version).ok_or("manifest: bad version")?;
        Ok(Self {
            version: String::from(version),
            size: size.ok_or("manifest: no size")?,
            sha256: sha256.ok_or("manifest: no sha256")?,
            signature: signature.ok_or("manifest: no signature")?,
        })
    }

    /// The exact bytes that the release workflow signs.
    pub fn signed_message(&self) -> String {
        format!("snowmeter-ota-v1\n{}\n{}\n{}\n", self.version, self.size, hex(&self.sha256))
    }

    /// Checks the signature with the public key compiled into the firmware.
    pub fn verify(&self, public_key: &[u8; 32]) -> Result<(), &'static str> {
        let key = VerifyingKey::from_bytes(public_key).map_err(|_| "invalid OTA public key")?;
        key.verify_strict(self.signed_message().as_bytes(), &Signature::from_bytes(&self.signature))
            .map_err(|_| "manifest signature is invalid")
    }
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

/// Parses `1.2.3`, `v1.2.3` or a `git describe` string such as `1.2.3-4-gabcdef-dirty`
/// into its release part.
pub fn parse_version(s: &str) -> Option<[u16; 3]> {
    let s = s.strip_prefix('v').unwrap_or(s);
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let mut v = [0u16; 3];
    for p in &mut v {
        *p = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(v)
}

/// Whether `latest` is a newer release than the running firmware. A development build
/// (`1.2.3-4-g…`) counts as at least `1.2.3`, so it is not "updated" back to that release.
pub fn is_newer(latest: &str, installed: &str) -> bool {
    match (parse_version(latest), parse_version(installed)) {
        (Some(l), Some(i)) => l > i,
        (Some(_), None) => true, // unknown local build: offer the release
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// URLs and HTTP responses
// ---------------------------------------------------------------------------

/// Splits `https://host[:port]/path?query` into host, port and path (with query).
pub fn split_https_url(url: &str) -> Option<(&str, u16, &str)> {
    let rest = url.strip_prefix("https://")?;
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], &rest[i..]),
        Some(_) => return None,
        None => (rest, "/"),
    };
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, p.parse().ok().filter(|&p| p != 0)?),
        None => (authority, 443),
    };
    (!host.is_empty() && !host.contains('@')).then_some((host, port, path))
}

#[derive(Debug, PartialEq, Eq)]
pub struct Response<'a> {
    pub status: u16,
    pub location: Option<&'a str>,
    pub content_length: Option<usize>,
    pub chunked: bool,
    /// Length of the status line and the headers, including the blank line.
    pub header_len: usize,
}

/// Parses a response head once `buf` holds all of it; `Ok(None)` means "read more".
pub fn parse_response(buf: &[u8]) -> Result<Option<Response<'_>>, &'static str> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = core::str::from_utf8(&buf[..end]).map_err(|_| "non-UTF-8 response head")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split(' ');
    if !parts.next().unwrap_or("").starts_with("HTTP/1.") {
        return Err("not an HTTP/1.x response");
    }
    let status = parts.next().and_then(|s| s.parse().ok()).ok_or("bad status line")?;

    let (mut location, mut content_length, mut chunked) = (None, None, false);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("location") {
            location = Some(value);
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.parse().map_err(|_| "bad Content-Length")?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        }
    }
    Ok(Some(Response { status, location, content_length, chunked, header_len: end + 4 }))
}

// ---------------------------------------------------------------------------
// Hex
// ---------------------------------------------------------------------------

pub fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.as_bytes();
    if b.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        let pair = core::str::from_utf8(&b[2 * i..2 * i + 2]).ok()?;
        *o = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Signed with a throwaway test key, not the release key.
    const TEST_PUBLIC_KEY: &str = "eba0b0253aee4db8b1fe899c2d2a97d386a068cef352a472c61e34672537fa2f";
    const TEST_MANIFEST: &str = "format=1
version=1.2.3
size=1000
sha256=71af5031200b2c77e178f3254b0f0ee5204eac18e06c92aab156d10bc85a8f1b
signature=052bc08e6e3827c6285b5ea092a37587e21a86ea7ebbad34f74e4331261b82450a1324253924bf77d57509ac949fa2df38288c9591c1c7c1d59eefe655dc8900
";

    fn key() -> [u8; 32] {
        parse_hex(TEST_PUBLIC_KEY).unwrap()
    }

    #[test]
    fn manifest_signed_by_openssl_verifies() {
        let m = Manifest::parse(TEST_MANIFEST).unwrap();
        assert_eq!(m.version, "1.2.3");
        assert_eq!(m.size, 1000);
        assert_eq!(m.verify(&key()), Ok(()));
    }

    #[test]
    fn tampered_manifest_is_rejected() {
        for (from, to) in [("version=1.2.3", "version=1.2.4"), ("size=1000", "size=1001"), ("sha256=71", "sha256=72")] {
            let m = Manifest::parse(&TEST_MANIFEST.replace(from, to)).unwrap();
            assert!(m.verify(&key()).is_err(), "{to}");
        }
        let mut other_key = key();
        other_key[0] ^= 1;
        assert!(Manifest::parse(TEST_MANIFEST).unwrap().verify(&other_key).is_err());
    }

    #[test]
    fn manifest_format_errors() {
        assert!(Manifest::parse("").is_err());
        assert!(Manifest::parse(&TEST_MANIFEST.replace("format=1", "format=2")).is_err());
        assert!(Manifest::parse(&TEST_MANIFEST.replace("version=1.2.3", "version=latest")).is_err());
        assert!(Manifest::parse(&TEST_MANIFEST.replace("size=1000\n", "")).is_err());
        assert!(Manifest::parse(&TEST_MANIFEST.replace("sha256=71", "sha256=7")).is_err());
        assert!(Manifest::parse(&format!("{TEST_MANIFEST}title=Snow\n# comment\n")).is_ok());
        assert!(Manifest::parse(&TEST_MANIFEST.replace('\n', "\r\n")).is_ok());
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("1.2.3"), Some([1, 2, 3]));
        assert_eq!(parse_version("v0.10.0"), Some([0, 10, 0]));
        assert_eq!(parse_version("0.2.0-3-g1a2b3c4-dirty"), Some([0, 2, 0]));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("1a2b3c4"), None);

        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.2.0-3-gabc"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("0.1.0", "1a2b3c4-dirty"));
        assert!(!is_newer("nonsense", "0.1.0"));
    }

    #[test]
    fn urls() {
        assert_eq!(
            split_https_url("https://github.com/o/r/releases/latest/download/snowmeter.manifest"),
            Some(("github.com", 443, "/o/r/releases/latest/download/snowmeter.manifest"))
        );
        assert_eq!(split_https_url("https://example.com"), Some(("example.com", 443, "/")));
        assert_eq!(split_https_url("https://a.b/x?sig=1&y=/z"), Some(("a.b", 443, "/x?sig=1&y=/z")));
        assert_eq!(split_https_url("https://192.168.1.10:8443/x"), Some(("192.168.1.10", 8443, "/x")));
        assert_eq!(split_https_url("http://github.com/"), None);
        assert_eq!(split_https_url("https://host:0/x"), None);
        assert_eq!(split_https_url("https://host:https/x"), None);
        assert_eq!(split_https_url("https://user@host/x"), None);
        assert_eq!(split_https_url("https:///x"), None);
    }

    #[test]
    fn responses() {
        let raw = b"HTTP/1.1 302 Found\r\nLocation: https://release-assets.example/x?a=1\r\nContent-Length: 0\r\n\r\n";
        let r = parse_response(raw).unwrap().unwrap();
        assert_eq!(r.status, 302);
        assert_eq!(r.location, Some("https://release-assets.example/x?a=1"));
        assert_eq!(r.content_length, Some(0));
        assert_eq!(r.header_len, raw.len());

        let r = parse_response(b"HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\n\r\n").unwrap().unwrap();
        assert!(r.chunked);
        assert_eq!(r.content_length, None);

        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\n"), Ok(None));
        assert!(parse_response(b"SSH-2.0\r\n\r\n").is_err());
    }

    #[test]
    fn hex_round_trip() {
        assert_eq!(parse_hex::<2>("0aFf"), Some([0x0a, 0xff]));
        assert_eq!(parse_hex::<2>("0aF"), None);
        assert_eq!(parse_hex::<1>("zz"), None);
        assert_eq!(hex(&[0x0a, 0xff]), "0aff");
    }
}
