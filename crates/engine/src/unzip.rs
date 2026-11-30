//! Unpacking a .zip archive (the helper tools ship as one), only what
//! is needed: stored and deflated files, no archive larger than 4 GB
//! (no ZIP64). Every name is checked before anything is written:
//! nothing is ever written outside the folder given, and every file's
//! size and CRC-32 must match its central-directory entry, or the
//! whole unpack stops with an error.

use anyhow::{anyhow, bail, Context};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const EOCD_SIG: u32 = 0x0605_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;

fn u16_at(b: &[u8], at: usize) -> anyhow::Result<u16> {
    b.get(at..at + 2)
        .map(|x| u16::from_le_bytes([x[0], x[1]]))
        .ok_or_else(|| anyhow!("the archive is cut short"))
}

fn u32_at(b: &[u8], at: usize) -> anyhow::Result<u32> {
    b.get(at..at + 4)
        .map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
        .ok_or_else(|| anyhow!("the archive is cut short"))
}

/// Where the End Of Central Directory record starts: it is the last
/// record in the file, followed only by its (up to 64 KiB) comment.
fn find_eocd(data: &[u8]) -> anyhow::Result<usize> {
    if data.len() < 22 {
        bail!("not a zip archive: too small");
    }
    let lowest = data.len().saturating_sub(22 + 65_535);
    let mut at = data.len() - 22;
    loop {
        if u32_at(data, at)? == EOCD_SIG && at + 22 + u16_at(data, at + 20)? as usize == data.len() {
            return Ok(at);
        }
        if at == lowest {
            bail!("not a zip archive: no end of central directory");
        }
        at -= 1;
    }
}

/// The path a name inside the archive may be written to, relative to
/// the destination — or an error when the name points anywhere else:
/// absolute paths, drive prefixes and `..` steps are all refused.
fn safe_relative_path(name: &str) -> anyhow::Result<PathBuf> {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        bail!("the archive holds a file with no name");
    }
    if bytes[0] == b'/' || bytes[0] == b'\\' {
        bail!("the archive holds an absolute path: {name}");
    }
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        bail!("the archive holds a drive path: {name}");
    }
    let mut out = PathBuf::new();
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => bail!("the archive holds a path outside its folder: {name}"),
            _ => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        bail!("the archive holds a file with no name: {name}");
    }
    Ok(out)
}

/// Unpack every file of the archive at `zip_path` into `dest`, making
/// subfolders as needed, and return the paths written (in archive
/// order). Stops at the first bad entry: nothing is half-trusted.
pub fn extract_zip(zip_path: &Path, dest: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let data = fs::read(zip_path)
        .with_context(|| format!("cannot read the archive {}", zip_path.display()))?;
    let eocd = find_eocd(&data)?;
    let total = u16_at(&data, eocd + 10)? as usize;
    let cd_size = u32_at(&data, eocd + 12)?;
    let cd_offset = u32_at(&data, eocd + 16)?;
    if total == 0xFFFF || cd_size == u32::MAX || cd_offset == u32::MAX {
        bail!("ZIP64 archives are not supported");
    }

    let mut written = Vec::new();
    let mut pos = cd_offset as usize;
    for _ in 0..total {
        if u32_at(&data, pos)? != CENTRAL_SIG {
            bail!("the archive's central directory is damaged");
        }
        let method = u16_at(&data, pos + 10)?;
        let crc = u32_at(&data, pos + 16)?;
        let comp_size = u32_at(&data, pos + 20)? as usize;
        let uncomp_size = u32_at(&data, pos + 24)? as usize;
        let name_len = u16_at(&data, pos + 28)? as usize;
        let extra_len = u16_at(&data, pos + 30)? as usize;
        let comment_len = u16_at(&data, pos + 32)? as usize;
        let local_offset = u32_at(&data, pos + 42)? as usize;
        let name_bytes = data
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(|| anyhow!("the archive is cut short"))?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        pos += 46 + name_len + extra_len + comment_len;

        // folder entries carry no data; their files arrive on their own
        if name.ends_with('/') || name.ends_with('\\') {
            continue;
        }
        let rel = safe_relative_path(&name)?;

        // the local header repeats the name (and may add extra fields),
        // so the data starts after both
        if u32_at(&data, local_offset)? != LOCAL_SIG {
            bail!("the archive's local header for {name} is damaged");
        }
        let local_name_len = u16_at(&data, local_offset + 26)? as usize;
        let local_extra_len = u16_at(&data, local_offset + 28)? as usize;
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let raw = data
            .get(data_start..data_start + comp_size)
            .ok_or_else(|| anyhow!("the archive is cut short"))?;

        let bytes = match method {
            0 => raw.to_vec(),
            8 => {
                // read at most one byte past the promised size, so a
                // lying header cannot make us unpack forever
                let mut out = Vec::with_capacity(uncomp_size);
                flate2::read::DeflateDecoder::new(raw)
                    .take(uncomp_size as u64 + 1)
                    .read_to_end(&mut out)
                    .with_context(|| format!("cannot inflate {name}"))?;
                out
            }
            _ => bail!("unsupported compression method {method} for {name}"),
        };
        if bytes.len() != uncomp_size {
            bail!(
                "size mismatch for {name}: the archive promises {uncomp_size} bytes, unpacking gave {}",
                bytes.len()
            );
        }
        if crc32fast::hash(&bytes) != crc {
            bail!("CRC mismatch for {name}: the file in the archive is damaged");
        }

        let out_path = dest.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot make the folder {}", parent.display()))?;
        }
        fs::write(&out_path, &bytes)
            .with_context(|| format!("cannot write {}", out_path.display()))?;
        written.push(out_path);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Entry {
        name: &'static str,
        method: u16,
        crc: u32,
        comp: Vec<u8>,
        uncomp_size: u32,
    }

    fn stored(name: &'static str, contents: &[u8]) -> Entry {
        Entry {
            name,
            method: 0,
            crc: crc32fast::hash(contents),
            comp: contents.to_vec(),
            uncomp_size: contents.len() as u32,
        }
    }

    fn deflated(name: &'static str, contents: &[u8]) -> Entry {
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(contents).unwrap();
        Entry {
            name,
            method: 8,
            crc: crc32fast::hash(contents),
            comp: enc.finish().unwrap(),
            uncomp_size: contents.len() as u32,
        }
    }

    /// A whole archive, built byte by byte: local headers, then the
    /// central directory, then the end record.
    fn build_zip(entries: &[Entry]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for e in entries {
            let local_offset = out.len() as u32;
            out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&e.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&e.crc.to_le_bytes());
            out.extend_from_slice(&(e.comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&e.uncomp_size.to_le_bytes());
            out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra length
            out.extend_from_slice(e.name.as_bytes());
            out.extend_from_slice(&e.comp);

            central.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central.extend_from_slice(&0u16.to_le_bytes()); // flags
            central.extend_from_slice(&e.method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // time
            central.extend_from_slice(&0u16.to_le_bytes()); // date
            central.extend_from_slice(&e.crc.to_le_bytes());
            central.extend_from_slice(&(e.comp.len() as u32).to_le_bytes());
            central.extend_from_slice(&e.uncomp_size.to_le_bytes());
            central.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra length
            central.extend_from_slice(&0u16.to_le_bytes()); // comment length
            central.extend_from_slice(&0u16.to_le_bytes()); // disk number
            central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
            central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(e.name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // disk
        out.extend_from_slice(&0u16.to_le_bytes()); // central-directory disk
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment length
        out
    }

    fn temp_dest(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "swiftget-unzip-test-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn stage_zip(dir: &Path, bytes: &[u8]) -> PathBuf {
        let zip_path = dir.join("archive.zip");
        fs::write(&zip_path, bytes).unwrap();
        zip_path
    }

    #[test]
    fn extracts_stored_and_deflated_entries() {
        let dir = temp_dest("both");
        let zip = stage_zip(
            &dir,
            &build_zip(&[
                stored("hello.txt", b"hello world"),
                deflated("sub/repeat.txt", b"abcabcabcabcabcabc"),
            ]),
        );
        let dest = dir.join("out");
        let written = extract_zip(&zip, &dest).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(fs::read(dest.join("hello.txt")).unwrap(), b"hello world");
        assert_eq!(
            fs::read(dest.join("sub/repeat.txt")).unwrap(),
            b"abcabcabcabcabcabc"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_a_parent_escape() {
        let dir = temp_dest("evil");
        let zip = stage_zip(&dir, &build_zip(&[stored("../evil.txt", b"nope")]));
        let dest = dir.join("out");
        let err = extract_zip(&zip, &dest).unwrap_err();
        assert!(
            err.to_string().contains("outside"),
            "unexpected error: {err}"
        );
        assert!(!dir.join("evil.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_a_corrupted_crc() {
        let dir = temp_dest("crc");
        let mut entry = stored("data.bin", b"some bytes");
        entry.crc ^= 0xFFFF; // the central directory now lies about the data
        let zip = stage_zip(&dir, &build_zip(&[entry]));
        let dest = dir.join("out");
        let err = extract_zip(&zip, &dest).unwrap_err();
        assert!(err.to_string().contains("CRC"), "unexpected error: {err}");
        assert!(!dest.join("data.bin").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_an_absolute_path() {
        let dir = temp_dest("abs");
        let zip = stage_zip(&dir, &build_zip(&[stored("/abs.txt", b"nope")]));
        let dest = dir.join("out");
        assert!(extract_zip(&zip, &dest).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
