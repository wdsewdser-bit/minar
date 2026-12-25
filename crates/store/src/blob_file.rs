//! The file of a blob: the content as it is, or packed with gzip.
//!
//! A packed file is always shorter than the content, and that is how it is told apart. So packing a file changes neither
//! its name, which is the hash of the content, nor its row.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use flate2::{read::GzDecoder, write::GzEncoder, Compression};

/// Only the start of a long content is packed first, so that a video or an archive costs next to nothing.
const SAMPLE_BYTES: usize = 64 * 1024;

/// Reads the content of a blob file. It is `InvalidData` if the file does not hold content of this length.
pub fn read_blob_file(path: &Path, content_len: u64) -> io::Result<Vec<u8>> {
    // One byte more is enough to see that something is too long.
    let limit = content_len.saturating_add(1);
    let file = File::open(path)?;
    let mut stored = Vec::with_capacity(file.metadata()?.len().min(limit) as usize);
    file.take(limit).read_to_end(&mut stored)?;
    if stored.len() as u64 == content_len {
        return Ok(stored);
    }
    let mut content = Vec::new();
    let unpacked = GzDecoder::new(stored.as_slice()).take(limit).read_to_end(&mut content);
    if unpacked.is_err() || content.len() as u64 != content_len {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the file of the blob is damaged"));
    }
    Ok(content)
}

/// Whether the file holds exactly the content with this hash.
pub(crate) fn is_valid_disk_blob(path: &Path, content_len: usize, blake3_hex: &str) -> bool {
    read_blob_file(path, content_len as u64).is_ok_and(|content| blake3::hash(&content).to_hex().as_str() == blake3_hex)
}

/// The packed content, or nothing if packing saves less than a tenth of it.
pub(crate) fn pack(content: &[u8]) -> Option<Vec<u8>> {
    if content.len() > 2 * SAMPLE_BYTES {
        gzip(&content[..SAMPLE_BYTES])?;
    }
    gzip(content)
}

fn gzip(content: &[u8]) -> Option<Vec<u8>> {
    let mut packed = GzEncoder::new(Vec::new(), Compression::fast());
    packed.write_all(content).ok()?;
    packed.finish().ok().filter(|packed| packed.len() <= content.len() / 10 * 9)
}
