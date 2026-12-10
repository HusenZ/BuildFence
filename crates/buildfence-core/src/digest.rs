//! SHA-256 content digests and snapshot identifiers.

use std::fmt;
use std::io::{self, Read};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

/// Size of the buffer used when streaming contents through the hasher.
pub(crate) const STREAM_BUF_SIZE: usize = 64 * 1024;

/// A SHA-256 digest.
///
/// The canonical text form is exactly 64 lowercase hexadecimal characters. Ordering is byte-wise,
/// which is the same as lexicographic ordering of the canonical text form.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest([u8; 32]);

/// Error returned when text is not a canonical digest.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DigestParseError {
    /// The text does not have exactly 64 characters.
    #[error("digest must be {expected} hex characters, found {found}")]
    Length {
        /// Required length.
        expected: usize,
        /// Length found.
        found: usize,
    },
    /// The text contains a character that is not lowercase hexadecimal.
    #[error("digest must contain only lowercase hex characters, found {0:?}")]
    InvalidChar(char),
}

impl Digest {
    /// Length of the text form, in characters.
    pub const HEX_LEN: usize = 64;
    /// Number of hex characters shown by [`Digest::short`].
    pub const SHORT_LEN: usize = 12;

    /// Wraps raw digest bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Hashes an in-memory byte slice.
    pub fn of_bytes(data: &[u8]) -> Self {
        Self(Sha256::digest(data).into())
    }

    /// Hashes everything a reader yields, returning the digest and the number of bytes read.
    pub fn of_reader<R: Read>(mut reader: R) -> io::Result<(Self, u64)> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUF_SIZE];
        let mut size = 0u64;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            hasher.update(&buf[..n]);
            size += n as u64;
        }
        Ok((Self(hasher.finalize().into()), size))
    }

    /// Returns the canonical 64-character lowercase hex form.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(Self::HEX_LEN);
        for byte in self.0 {
            out.push(HEX[usize::from(byte >> 4)] as char);
            out.push(HEX[usize::from(byte & 0x0f)] as char);
        }
        out
    }

    /// Returns an abbreviated hex form for human-readable output.
    pub fn short(&self) -> String {
        let mut hex = self.to_hex();
        hex.truncate(Self::SHORT_LEN);
        hex
    }
}

/// Incremental SHA-256 hasher that also counts bytes; used where contents are hashed while
/// being copied somewhere else.
pub(crate) struct CountingHasher {
    hasher: Sha256,
    size: u64,
}

impl CountingHasher {
    pub(crate) fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            size: 0,
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.hasher.update(data);
        self.size += data.len() as u64;
    }

    pub(crate) fn finish(self) -> (Digest, u64) {
        (Digest(self.hasher.finalize().into()), self.size)
    }
}

fn hex_value(c: char) -> Result<u8, DigestParseError> {
    match c {
        '0'..='9' => Ok(c as u8 - b'0'),
        'a'..='f' => Ok(c as u8 - b'a' + 10),
        _ => Err(DigestParseError::InvalidChar(c)),
    }
}

impl FromStr for Digest {
    type Err = DigestParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let found = s.chars().count();
        if found != Self::HEX_LEN {
            return Err(DigestParseError::Length {
                expected: Self::HEX_LEN,
                found,
            });
        }
        let mut bytes = [0u8; 32];
        let mut chars = s.chars();
        for byte in &mut bytes {
            // Both unwraps are guarded by the length check above.
            let hi = hex_value(chars.next().unwrap_or('\0'))?;
            let lo = hex_value(chars.next().unwrap_or('\0'))?;
            *byte = (hi << 4) | lo;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({})", self.to_hex())
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Identifier of a snapshot: the SHA-256 digest of its canonical manifest bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(Digest);

impl SnapshotId {
    /// Wraps the digest of a manifest.
    pub const fn from_digest(digest: Digest) -> Self {
        Self(digest)
    }

    /// The digest of the manifest bytes.
    pub const fn digest(&self) -> &Digest {
        &self.0
    }

    /// Abbreviated form for human-readable output.
    pub fn short(&self) -> String {
        self.0.short()
    }
}

impl FromStr for SnapshotId {
    type Err = DigestParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self)
    }
}

impl fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SnapshotId({})", self.0.to_hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Published SHA-256 test vectors (FIPS 180-2 / NIST CSRC examples).
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn matches_published_test_vectors() {
        assert_eq!(Digest::of_bytes(b"").to_hex(), EMPTY);
        assert_eq!(Digest::of_bytes(b"abc").to_hex(), ABC);
    }

    #[test]
    fn identical_contents_produce_identical_digests() {
        let a = Digest::of_bytes(b"same bytes\n");
        let owned: Vec<u8> = Vec::from("same bytes\n");
        let b = Digest::of_bytes(&owned);
        assert_eq!(a, b);
        assert_ne!(a, Digest::of_bytes(b"same bytes"));
    }

    #[test]
    fn streaming_and_one_shot_hashing_agree_across_buffer_boundaries() {
        let data: Vec<u8> = (0..(STREAM_BUF_SIZE * 3 + 7))
            .map(|i| (i % 251) as u8)
            .collect();
        let (streamed, size) = Digest::of_reader(&data[..]).unwrap();
        assert_eq!(streamed, Digest::of_bytes(&data));
        assert_eq!(size, data.len() as u64);

        let mut counting = CountingHasher::new();
        for chunk in data.chunks(1000) {
            counting.update(chunk);
        }
        assert_eq!(counting.finish(), (streamed, size));
    }

    #[test]
    fn hex_round_trip() {
        let d = Digest::of_bytes(b"round trip");
        assert_eq!(d.to_hex().parse::<Digest>().unwrap(), d);
        assert_eq!(d.to_string(), d.to_hex());
        assert_eq!(d.short().len(), Digest::SHORT_LEN);
    }

    #[test]
    fn rejects_non_canonical_text() {
        assert_eq!(
            "abc".parse::<Digest>(),
            Err(DigestParseError::Length {
                expected: 64,
                found: 3
            })
        );
        let upper = ABC.to_uppercase();
        assert_eq!(
            upper.parse::<Digest>(),
            Err(DigestParseError::InvalidChar('B'))
        );
        let mut bad = ABC.to_string();
        bad.replace_range(10..11, "g");
        assert_eq!(
            bad.parse::<Digest>(),
            Err(DigestParseError::InvalidChar('g'))
        );
    }

    #[test]
    fn serializes_as_hex_string() {
        let d = Digest::of_bytes(b"abc");
        assert_eq!(serde_json::to_string(&d).unwrap(), format!("\"{ABC}\""));
        let back: Digest = serde_json::from_str(&format!("\"{ABC}\"")).unwrap();
        assert_eq!(back, d);
        assert!(serde_json::from_str::<Digest>("\"ABC\"").is_err());
    }
}
