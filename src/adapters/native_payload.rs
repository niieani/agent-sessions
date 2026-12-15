//! Native payload files that a vendor stores zstd-compressed.
//!
//! Codex compresses idle rollouts in place (`rollout-….jsonl` becomes
//! `rollout-….jsonl.zst`, mtime kept) and decompresses them again when a
//! Session resumes. The compressed file holds exactly the plain file's bytes,
//! so Capture reads it decoded and records the decoded size: a Session keeps
//! one revision however it is stored.

use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const SUFFIX: &str = ".zst";

/// Whether a native payload path names a zstd-compressed file.
pub(crate) fn is_compressed(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(SUFFIX))
}

/// The file name without the compression suffix.
pub(crate) fn plain_name(name: &str) -> &str {
    name.strip_suffix(SUFFIX).unwrap_or(name)
}

/// The other representation of the same payload (plain ↔ compressed).
pub(crate) fn sibling(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    Some(match name.strip_suffix(SUFFIX) {
        Some(plain) => path.with_file_name(plain),
        None => path.with_file_name(format!("{name}{SUFFIX}")),
    })
}

/// The payload's decoded size: the file length, or for a compressed file the
/// frame's recorded content size (decoding to count it when not recorded).
pub(crate) fn logical_size(path: &Path, metadata: &Metadata) -> Result<u64> {
    if !is_compressed(path) {
        return Ok(metadata.len());
    }
    let mut file =
        File::open(path).with_context(|| format!("opening native payload {}", path.display()))?;
    let mut header = [0_u8; 18];
    let read = read_up_to(&mut file, &mut header)?;
    if let Ok(Some(size)) = zstd::zstd_safe::get_frame_content_size(&header[..read]) {
        // One frame that declares its size: Codex pledges it when compressing.
        if frame_is_whole_file(path, metadata)? {
            return Ok(size);
        }
    }
    let file = File::open(path)?;
    let mut decoder = zstd::stream::read::Decoder::new(file)
        .with_context(|| format!("decoding native payload {}", path.display()))?;
    std::io::copy(&mut decoder, &mut std::io::sink())
        .with_context(|| format!("decoding native payload {}", path.display()))
}

/// A reader over the payload's decoded bytes.
pub(crate) fn decoded<'a>(file: &'a File, path: &Path) -> Result<Box<dyn Read + 'a>> {
    Ok(if is_compressed(path) {
        Box::new(
            zstd::stream::read::Decoder::new(file)
                .with_context(|| format!("decoding native payload {}", path.display()))?,
        )
    } else {
        Box::new(file)
    })
}

fn read_up_to(file: &mut File, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..])? {
            0 => break,
            read => filled += read,
        }
    }
    Ok(filled)
}

/// A header-declared size only describes its own frame; trust it only when
/// that frame spans the whole file. Walks block headers with seeks, so
/// memory stays bounded whatever the file size.
fn frame_is_whole_file(path: &Path, metadata: &Metadata) -> Result<bool> {
    use std::io::{Seek, SeekFrom};
    let mut file = File::open(path)?;
    let mut head = [0_u8; 5];
    if read_up_to(&mut file, &mut head)? < 5 || head[..4] != [0x28, 0xb5, 0x2f, 0xfd] {
        return Ok(false);
    }
    let descriptor = head[4];
    let single_segment = descriptor & 0x20 != 0;
    let checksum = descriptor & 0x04 != 0;
    let dictionary = [0, 1, 2, 4][usize::from(descriptor & 0x03)];
    let content_size = match descriptor >> 6 {
        0 => u64::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut offset = 5 + u64::from(!single_segment) + dictionary + content_size;
    loop {
        file.seek(SeekFrom::Start(offset))?;
        let mut block = [0_u8; 3];
        if read_up_to(&mut file, &mut block)? < 3 {
            return Ok(false);
        }
        let header = u32::from(block[0]) | u32::from(block[1]) << 8 | u32::from(block[2]) << 16;
        let last = header & 1 != 0;
        let size = match (header >> 1) & 3 {
            1 => 1, // RLE block: one byte repeated
            3 => return Ok(false),
            _ => u64::from(header >> 3),
        };
        offset += 3 + size;
        if last {
            break;
        }
    }
    Ok(offset + if checksum { 4 } else { 0 } == metadata.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compressed_payload_reads_and_sizes_as_its_plain_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let plain = b"{\"a\":1}\n{\"b\":2}\n".repeat(50);
        let pledged = dir.path().join("pledged.jsonl.zst");
        {
            let mut encoder =
                zstd::stream::write::Encoder::new(File::create(&pledged).unwrap(), 3).unwrap();
            encoder
                .set_pledged_src_size(Some(plain.len() as u64))
                .unwrap();
            std::io::Write::write_all(&mut encoder, &plain).unwrap();
            encoder.finish().unwrap();
        }
        // Two frames, no declared size: counted by decoding.
        let framed = dir.path().join("framed.jsonl.zst");
        let mut bytes = zstd::stream::encode_all(&plain[..10], 0).unwrap();
        bytes.extend(zstd::stream::encode_all(&plain[10..], 0).unwrap());
        std::fs::write(&framed, bytes).unwrap();
        for path in [&pledged, &framed] {
            let metadata = std::fs::metadata(path).unwrap();
            assert_eq!(logical_size(path, &metadata).unwrap(), plain.len() as u64);
            let file = File::open(path).unwrap();
            let mut out = Vec::new();
            decoded(&file, path).unwrap().read_to_end(&mut out).unwrap();
            assert_eq!(out, plain);
        }
        assert_eq!(sibling(&pledged).unwrap(), dir.path().join("pledged.jsonl"));
        assert_eq!(
            sibling(&dir.path().join("x.jsonl")).unwrap(),
            dir.path().join("x.jsonl.zst")
        );
    }
}
