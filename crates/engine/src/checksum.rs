//! Making sure a finished file is the one the site meant: its checksum
//! (a hash the user pasted, or one the server sent with the file) is
//! worked out again from the bytes on the disk and compared.
//!
//! Nothing here trusts the expected value: [`Expected::parse`] only
//! accepts clean hex of exactly the right length for its algorithm,
//! with or without an `md5:` / `sha1:` / `sha256:` / `sha512:` prefix.

use anyhow::Context;
use sha2::Digest;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// The kinds of hash a checksum can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algo {
    /// How many hex characters this algorithm's digest has.
    fn hex_len(self) -> usize {
        match self {
            Algo::Md5 => 32,
            Algo::Sha1 => 40,
            Algo::Sha256 => 64,
            Algo::Sha512 => 128,
        }
    }
}

/// A checksum to check a file against: which hash, and its hex value
/// (always lowercase, as [`Expected::parse`] normalizes it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub algo: Algo,
    pub hex: String,
}

impl Expected {
    /// Read a checksum from text: an optional case-insensitive prefix
    /// (`md5:`, `sha1:`, `sha256:`, `sha512:`) or bare hex, whose length
    /// then says the algorithm (32/40/64/128 characters). The hex must be
    /// valid and exactly as long as the named (or inferred) algorithm
    /// needs; anything else is `None`.
    pub fn parse(s: &str) -> Option<Expected> {
        let s = s.trim().to_lowercase();
        let (named, hex) = if let Some(h) = s.strip_prefix("md5:") {
            (Some(Algo::Md5), h)
        } else if let Some(h) = s.strip_prefix("sha1:") {
            (Some(Algo::Sha1), h)
        } else if let Some(h) = s.strip_prefix("sha256:") {
            (Some(Algo::Sha256), h)
        } else if let Some(h) = s.strip_prefix("sha512:") {
            (Some(Algo::Sha512), h)
        } else {
            (None, s.as_str())
        };
        let hex = hex.trim();
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let algo = match named {
            // a prefix is only believable with its own digest length
            Some(a) if hex.len() == a.hex_len() => a,
            Some(_) => return None,
            None => match hex.len() {
                32 => Algo::Md5,
                40 => Algo::Sha1,
                64 => Algo::Sha256,
                128 => Algo::Sha512,
                _ => return None,
            },
        };
        Some(Expected {
            algo,
            hex: hex.to_string(),
        })
    }
}

/// The hex digest of a file, read in 64 KiB pieces so even a very large
/// download is never held in memory.
pub fn digest_hex(path: &Path, algo: Algo) -> anyhow::Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("cannot open {} for its checksum", path.display()))?;
    match algo {
        Algo::Md5 => digest_stream::<md5::Md5>(&mut file),
        Algo::Sha1 => digest_stream::<sha1::Sha1>(&mut file),
        Algo::Sha256 => digest_stream::<sha2::Sha256>(&mut file),
        Algo::Sha512 => digest_stream::<sha2::Sha512>(&mut file),
    }
}

fn digest_stream<D: Digest>(input: &mut impl Read) -> anyhow::Result<String> {
    let mut hasher = D::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).context("cannot read the file")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// `true` when the file on disk hashes to the expected checksum.
pub fn verify(path: &Path, expected: &Expected) -> anyhow::Result<bool> {
    let actual = digest_hex(path, expected.algo)?;
    Ok(actual == expected.hex.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // the well-known digests of "abc"
    const MD5_ABC: &str = "900150983cd24fb0d6963f7d28e17f72";
    const SHA1_ABC: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";
    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const SHA512_ABC: &str = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";

    fn temp_file(tag: &str, contents: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "swiftget-checksum-test-{}-{tag}",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn digests_match_the_known_vectors() {
        let path = temp_file("vectors", b"abc");
        assert_eq!(digest_hex(&path, Algo::Md5).unwrap(), MD5_ABC);
        assert_eq!(digest_hex(&path, Algo::Sha1).unwrap(), SHA1_ABC);
        assert_eq!(digest_hex(&path, Algo::Sha256).unwrap(), SHA256_ABC);
        assert_eq!(digest_hex(&path, Algo::Sha512).unwrap(), SHA512_ABC);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn verify_accepts_the_right_hash_and_rejects_a_wrong_one() {
        let path = temp_file("verify", b"abc");
        let right = Expected::parse(SHA256_ABC).unwrap();
        assert!(verify(&path, &right).unwrap());
        let wrong = Expected::parse(&"0".repeat(64)).unwrap();
        assert!(!verify(&path, &wrong).unwrap());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_infers_the_algorithm_from_the_length() {
        assert_eq!(Expected::parse(MD5_ABC).unwrap().algo, Algo::Md5);
        assert_eq!(Expected::parse(SHA1_ABC).unwrap().algo, Algo::Sha1);
        assert_eq!(Expected::parse(SHA256_ABC).unwrap().algo, Algo::Sha256);
        assert_eq!(Expected::parse(SHA512_ABC).unwrap().algo, Algo::Sha512);
    }

    #[test]
    fn parse_accepts_prefixes_and_normalizes_case() {
        let e = Expected::parse(
            "  SHA256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD ",
        )
        .unwrap();
        assert_eq!(e.algo, Algo::Sha256);
        assert_eq!(e.hex, SHA256_ABC);
        let e = Expected::parse("md5:900150983CD24FB0D6963F7D28E17F72").unwrap();
        assert_eq!(e.algo, Algo::Md5);
        assert_eq!(e.hex, MD5_ABC);
    }

    #[test]
    fn parse_rejects_anything_that_is_not_clean_hex_of_a_known_length() {
        assert!(Expected::parse("").is_none());
        assert!(Expected::parse("abcd").is_none()); // too short for any hash
        assert!(Expected::parse(&"z".repeat(64)).is_none()); // right length, not hex
        assert!(Expected::parse(&format!("md5:{SHA1_ABC}")).is_none()); // prefix/length clash
        assert!(Expected::parse(&format!("sha256:{}", &SHA256_ABC[..63])).is_none()); // one short
        assert!(Expected::parse("900150983cd24fb0d6963f7d28e17f7").is_none()); // 31 chars
        assert!(Expected::parse("not a checksum at all").is_none());
    }
}
