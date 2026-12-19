//! Read-only access to generation-scoped OMBA blocks (feature 009).

use std::{
    collections::HashMap,
    fs::File,
    io,
    path::{Path, PathBuf},
};

use memmap2::Mmap;
use omo_protocol::data_source::{BlockPixelFormat, BlockTransport, NumericBlockRef};
use sha2::{Digest, Sha256};
use thiserror::Error;

const HEADER_LEN: u64 = 64;
const HEADER_MAGIC: &[u8; 4] = b"OMBA";
const HEADER_VERSION: u16 = 1;

#[derive(Debug, Error)]
pub enum BlockReaderError {
    #[error("arena file operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("block transport is not an ArenaSlice")]
    WrongTransport,
    #[error("arena slice is outside the mapped file or misaligned")]
    InvalidBounds,
    #[error("invalid OMBA header: {0}")]
    InvalidHeader(&'static str),
    #[error("block identifier does not match the OMBA header")]
    BlockIdMismatch,
    #[error("block payload SHA-256 does not match content_sha256")]
    DigestMismatch,
    #[error("R32Float payload length is not a multiple of four")]
    InvalidFloatLength,
    #[error("block pixel format is not R32Float")]
    WrongPixelFormat,
}

/// Read-only arena mappings, refreshed when an append grows the file.
#[derive(Default)]
pub struct BlockReader {
    mappings: HashMap<PathBuf, Mmap>,
}

impl BlockReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate an OMBA reference and return a copy of its payload bytes.
    pub fn read(&mut self, block: &NumericBlockRef) -> Result<Vec<u8>, BlockReaderError> {
        let BlockTransport::ArenaSlice {
            arena_path,
            offset,
            byte_len,
        } = &block.transport
        else {
            return Err(BlockReaderError::WrongTransport);
        };
        if *offset < HEADER_LEN || *offset % HEADER_LEN != 0 {
            return Err(BlockReaderError::InvalidBounds);
        }
        let end = offset
            .checked_add(*byte_len)
            .ok_or(BlockReaderError::InvalidBounds)?;
        let path = PathBuf::from(arena_path);
        let map = self.mapping(&path)?;
        if end > map.len() as u64 {
            return Err(BlockReaderError::InvalidBounds);
        }
        let header_start =
            usize::try_from(offset - HEADER_LEN).map_err(|_| BlockReaderError::InvalidBounds)?;
        let payload_start =
            usize::try_from(*offset).map_err(|_| BlockReaderError::InvalidBounds)?;
        let payload_end = usize::try_from(end).map_err(|_| BlockReaderError::InvalidBounds)?;
        let header = &map[header_start..payload_start];
        validate_header(header, block, *byte_len)?;
        let payload = &map[payload_start..payload_end];
        let digest = lower_hex(&Sha256::digest(payload));
        if digest != block.content_sha256 {
            return Err(BlockReaderError::DigestMismatch);
        }
        Ok(payload.to_vec())
    }

    /// Read a validated little-endian `R32Float` payload.
    pub fn read_f32(&mut self, block: &NumericBlockRef) -> Result<Vec<f32>, BlockReaderError> {
        if block.pixel_format != BlockPixelFormat::R32Float {
            return Err(BlockReaderError::WrongPixelFormat);
        }
        let bytes = self.read(block)?;
        let chunks = bytes.as_chunks::<4>();
        if !chunks.1.is_empty() {
            return Err(BlockReaderError::InvalidFloatLength);
        }
        Ok(chunks
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect())
    }

    fn mapping(&mut self, path: &Path) -> Result<&Mmap, BlockReaderError> {
        let len = path.metadata()?.len();
        let refresh = self
            .mappings
            .get(path)
            .is_none_or(|mapping| mapping.len() as u64 != len);
        if refresh {
            let file = File::open(path)?;
            // SAFETY: files are append-only during a generation and this mapping is read-only;
            // the supervisor removes the generation only after it is no longer current.
            let mapping = unsafe { Mmap::map(&file)? };
            self.mappings.insert(path.to_owned(), mapping);
        }
        Ok(self.mappings.get(path).expect("mapping inserted above"))
    }
}

fn validate_header(
    header: &[u8],
    block: &NumericBlockRef,
    byte_len: u64,
) -> Result<(), BlockReaderError> {
    if header.len() != HEADER_LEN as usize {
        return Err(BlockReaderError::InvalidBounds);
    }
    if &header[0..4] != HEADER_MAGIC {
        return Err(BlockReaderError::InvalidHeader("magic"));
    }
    if u16::from_le_bytes([header[4], header[5]]) != HEADER_VERSION {
        return Err(BlockReaderError::InvalidHeader("version"));
    }
    if u16::from_le_bytes([header[6], header[7]]) != 0 {
        return Err(BlockReaderError::InvalidHeader("flags"));
    }
    if header[24..64].iter().any(|byte| *byte != 0) {
        return Err(BlockReaderError::InvalidHeader("reserved bytes"));
    }
    let expected_id_hash = block_id_hash(&block.block_id);
    let actual_id_hash = u64::from_le_bytes(header[8..16].try_into().unwrap());
    if actual_id_hash != expected_id_hash {
        return Err(BlockReaderError::BlockIdMismatch);
    }
    let header_len = u64::from_le_bytes(header[16..24].try_into().unwrap());
    if header_len != byte_len {
        return Err(BlockReaderError::InvalidHeader("payload length"));
    }
    Ok(())
}

fn block_id_hash(block_id: &str) -> u64 {
    let digest = Sha256::digest(block_id.as_bytes());
    u64::from_le_bytes(digest[..8].try_into().unwrap())
}

fn lower_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{fs::OpenOptions, io::Write};

    use omo_protocol::{
        data_source::{
            BlockPixelFormat, BlockTransport, GridGeometry, NumericBlockRef, ValueDecoderSpec,
        },
        map::{MapBbox, ValueProvenance},
    };
    use sha2::{Digest, Sha256};

    use super::{BlockReader, BlockReaderError, HEADER_LEN, lower_hex};

    fn make_block(path: &Path, id: &str, bytes: &[u8]) -> NumericBlockRef {
        let mut header = [0u8; 64];
        header[..4].copy_from_slice(b"OMBA");
        header[4..6].copy_from_slice(&1u16.to_le_bytes());
        let digest = Sha256::digest(id.as_bytes());
        header[8..16]
            .copy_from_slice(&u64::from_le_bytes(digest[..8].try_into().unwrap()).to_le_bytes());
        header[16..24].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        let start = file.metadata().unwrap().len();
        assert_eq!(start % HEADER_LEN, 0);
        file.write_all(&header).unwrap();
        file.write_all(bytes).unwrap();
        let pad = (64 - (bytes.len() % 64)) % 64;
        file.write_all(&vec![0; pad]).unwrap();
        file.flush().unwrap();
        NumericBlockRef {
            block_id: id.into(),
            source_id: "s".into(),
            generation: 1,
            provenance: ValueProvenance::NativeNumeric,
            geometry: GridGeometry::RegularLonLat {
                bbox: MapBbox {
                    lat_min: 0.0,
                    lat_max: 1.0,
                    lon_spans: vec![[-1.0, 1.0]],
                },
                width: 1,
                height: 1,
                lat_ascending: true,
            },
            pixel_format: BlockPixelFormat::R32Float,
            decoder: ValueDecoderSpec::DisplayOnly,
            transport: BlockTransport::ArenaSlice {
                arena_path: path.to_string_lossy().into_owned(),
                offset: start + HEADER_LEN,
                byte_len: bytes.len() as u64,
            },
            content_sha256: lower_hex(&Sha256::digest(bytes)),
        }
    }

    use std::path::Path;

    #[test]
    fn reads_and_decodes_a_valid_arena_slice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.arena");
        let block = make_block(&path, "b1", &1.5f32.to_le_bytes());
        let mut reader = BlockReader::new();
        assert_eq!(reader.read_f32(&block).unwrap(), vec![1.5]);
    }

    #[test]
    fn rejects_bad_magic_version_bounds_and_digest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.arena");
        let mut block = make_block(&path, "b1", b"payload");
        let mut reader = BlockReader::new();
        let original = std::fs::read(&path).unwrap();
        for (index, replacement) in [(0usize, b'X'), (4, 2), (6, 1), (16, 1), (24, 1)] {
            let mut bytes = original.clone();
            bytes[index] = replacement;
            std::fs::write(&path, bytes).unwrap();
            reader.mappings.clear();
            let error = reader.read(&block).unwrap_err();
            assert!(matches!(error, BlockReaderError::InvalidHeader(_)));
        }
        std::fs::write(&path, &original).unwrap();
        reader.mappings.clear();
        block.block_id = "wrong-id".into();
        assert!(matches!(
            reader.read(&block),
            Err(BlockReaderError::BlockIdMismatch)
        ));
        block.block_id = "b1".into();
        if let BlockTransport::ArenaSlice { offset, .. } = &mut block.transport {
            *offset += 1;
        }
        assert!(matches!(
            reader.read(&block),
            Err(BlockReaderError::InvalidBounds)
        ));
        if let BlockTransport::ArenaSlice {
            offset, byte_len, ..
        } = &mut block.transport
        {
            *offset = HEADER_LEN + original.len() as u64;
            *byte_len = 100;
        }
        assert!(matches!(
            reader.read(&block),
            Err(BlockReaderError::InvalidBounds)
        ));
        std::fs::write(&path, &original[..original.len() - 1]).unwrap();
        reader.mappings.clear();
        assert!(matches!(
            reader.read(&block),
            Err(BlockReaderError::InvalidBounds)
        ));
    }

    #[test]
    fn rejects_payload_checksum_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.arena");
        let mut block = make_block(&path, "b1", b"payload");
        block.content_sha256 = "0".repeat(64);
        let mut reader = BlockReader::new();
        assert!(matches!(
            reader.read(&block),
            Err(BlockReaderError::DigestMismatch)
        ));
    }

    #[test]
    fn remaps_when_arena_grows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocks.arena");
        let first = make_block(&path, "b1", b"one");
        let mut reader = BlockReader::new();
        assert_eq!(reader.read(&first).unwrap(), b"one");
        let second = make_block(&path, "b2", b"two");
        assert_eq!(reader.read(&second).unwrap(), b"two");
    }
}
