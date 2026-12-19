//! Generation-scoped append-only OMBA block storage.
//!
//! Each record starts on a 64-byte boundary and contains a 64-byte header followed by the raw
//! payload and zero padding to the next boundary. Rotation retains completed segments in the
//! generation directory; generation cleanup is responsible for removing them. A block reference
//! is usable only while its referenced segment still exists.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use memmap2::Mmap;
use omo_protocol::data_source::{BlockTransport, NumericBlockRef};
use sha2::{Digest, Sha256};
use thiserror::Error;

const HEADER_LEN: u64 = 64;
const ALIGNMENT: u64 = 64;
const HEADER_MAGIC: &[u8; 4] = b"OMBA";
const HEADER_VERSION: u16 = 1;
/// Default soft cap for one writable arena segment.
pub const DEFAULT_SOFT_CAP_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum BlockArenaError {
    #[error("block arena file operation failed: {0}")]
    Io(#[from] io::Error),
    #[error("block arena soft cap must be greater than zero")]
    InvalidSoftCap,
    #[error("block record length exceeds the supported range")]
    RecordTooLarge,
    #[error("block reference does not use ArenaSlice transport")]
    NotArenaSlice,
    #[error("arena slice is outside the file or has an invalid payload offset")]
    SliceOutOfBounds,
    #[error("invalid OMBA header: {0}")]
    InvalidHeader(&'static str),
    #[error("block identifier does not match the OMBA header")]
    BlockIdMismatch,
    #[error("block payload SHA-256 does not match the reference")]
    DigestMismatch,
}

struct ArenaSegment {
    path: PathBuf,
    file: File,
    byte_len: u64,
}

/// Single-writer arena for one worker generation.
///
/// `session_tmp` is the session temporary directory; files are created lazily under
/// `results/g{generation}/`. Rotation happens before a record would take the active file past the
/// configured soft cap. A single record larger than the cap is written to its own segment.
pub struct BlockArenaWriter {
    generation_dir: PathBuf,
    soft_cap_bytes: u64,
    next_sequence: u64,
    active: Option<ArenaSegment>,
}

impl BlockArenaWriter {
    /// Create a writer using the default 256 MiB per-segment soft cap.
    pub fn new(session_tmp: impl AsRef<Path>, generation: u64) -> Result<Self, BlockArenaError> {
        Self::with_soft_cap(session_tmp, generation, DEFAULT_SOFT_CAP_BYTES)
    }

    /// Create a writer with a configurable per-segment soft cap.
    ///
    /// The directory and initial arena file are created on the first append.
    pub fn with_soft_cap(
        session_tmp: impl AsRef<Path>,
        generation: u64,
        soft_cap_bytes: u64,
    ) -> Result<Self, BlockArenaError> {
        if soft_cap_bytes == 0 {
            return Err(BlockArenaError::InvalidSoftCap);
        }
        Ok(Self {
            generation_dir: session_tmp
                .as_ref()
                .join("results")
                .join(format!("g{generation}")),
            soft_cap_bytes,
            next_sequence: 1,
            active: None,
        })
    }

    /// Append a block and return its protocol transport and lowercase payload SHA-256.
    ///
    /// The returned `ArenaSlice.offset` points to the payload, exactly 64 bytes after its record
    /// header. Rotation preserves prior files; external generation cleanup may remove them later.
    pub fn append(
        &mut self,
        block_id: &str,
        payload: &[u8],
    ) -> Result<(BlockTransport, String), BlockArenaError> {
        let payload_len =
            u64::try_from(payload.len()).map_err(|_| BlockArenaError::RecordTooLarge)?;
        let record_len = aligned_record_len(payload_len)?;
        self.prepare_segment(record_len)?;

        let segment = self
            .active
            .as_mut()
            .expect("segment prepared before append");
        let record_start = align_up(segment.byte_len)?;
        let gap = record_start - segment.byte_len;
        let payload_offset = record_start
            .checked_add(HEADER_LEN)
            .ok_or(BlockArenaError::RecordTooLarge)?;
        let next_len = record_start
            .checked_add(record_len)
            .ok_or(BlockArenaError::RecordTooLarge)?;
        let mut header = [0u8; HEADER_LEN as usize];
        header[0..4].copy_from_slice(HEADER_MAGIC);
        header[4..6].copy_from_slice(&HEADER_VERSION.to_le_bytes());
        header[6..8].copy_from_slice(&0u16.to_le_bytes());
        header[8..16].copy_from_slice(&block_id_hash(block_id).to_le_bytes());
        header[16..24].copy_from_slice(&payload_len.to_le_bytes());
        // Bytes 24..64 are the reserved zero-filled header region.

        let record_result = (|| -> io::Result<()> {
            segment.file.seek(SeekFrom::Start(segment.byte_len))?;
            if gap > 0 {
                segment.file.write_all(&[0u8; 63][..gap as usize])?;
            }
            segment.file.write_all(&header)?;
            segment.file.write_all(payload)?;
            let padding_len = usize::try_from(record_len - HEADER_LEN - payload_len)
                .expect("record padding is at most 63 bytes");
            segment.file.write_all(&[0u8; 63][..padding_len])?;
            segment.file.flush()
        })();

        if let Err(error) = record_result {
            // Do not let a partial write make the next append appear to be a valid record.
            let rollback = segment
                .file
                .set_len(segment.byte_len)
                .and_then(|()| {
                    segment
                        .file
                        .seek(SeekFrom::Start(segment.byte_len))
                        .map(|_| ())
                })
                .and_then(|()| segment.file.flush());
            if let Err(rollback_error) = rollback {
                return Err(BlockArenaError::Io(io::Error::other(format!(
                    "record write failed ({error}); rollback failed ({rollback_error})"
                ))));
            }
            return Err(BlockArenaError::Io(error));
        }

        segment.byte_len = next_len;
        let transport = BlockTransport::ArenaSlice {
            arena_path: segment.path.to_string_lossy().into_owned(),
            offset: payload_offset,
            byte_len: payload_len,
        };
        let content_sha256 = hex::encode(Sha256::digest(payload));
        Ok((transport, content_sha256))
    }

    /// Directory containing this generation's arena segments.
    pub fn generation_dir(&self) -> &Path {
        &self.generation_dir
    }

    /// Path of the currently writable segment, or `None` before the first append.
    pub fn active_path(&self) -> Option<&Path> {
        self.active.as_ref().map(|segment| segment.path.as_path())
    }

    /// Configured soft cap in bytes.
    pub fn soft_cap_bytes(&self) -> u64 {
        self.soft_cap_bytes
    }

    fn prepare_segment(&mut self, next_record_len: u64) -> Result<(), BlockArenaError> {
        if let Some(active) = &self.active {
            let would_exceed = active
                .byte_len
                .checked_add(next_record_len)
                .is_none_or(|size| size > self.soft_cap_bytes);
            if active.byte_len > 0 && would_exceed {
                self.active = Some(self.create_rotated_segment()?);
            }
        } else {
            self.active = Some(self.create_initial_segment()?);
        }
        Ok(())
    }

    fn create_initial_segment(&self) -> Result<ArenaSegment, BlockArenaError> {
        fs::create_dir_all(&self.generation_dir)?;
        let path = self.generation_dir.join("blocks.arena");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(ArenaSegment {
            path,
            file,
            byte_len: 0,
        })
    }

    fn create_rotated_segment(&mut self) -> Result<ArenaSegment, BlockArenaError> {
        loop {
            let sequence = self.next_sequence;
            self.next_sequence = self
                .next_sequence
                .checked_add(1)
                .ok_or(BlockArenaError::RecordTooLarge)?;
            let path = self.generation_dir.join(format!("blocks_{sequence}.arena"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(ArenaSegment {
                        path,
                        file,
                        byte_len: 0,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(BlockArenaError::Io(error)),
            }
        }
    }
}

/// Read-only validated view of one arena payload.
pub struct BlockArenaReader {
    path: PathBuf,
    mmap: Mmap,
    payload_start: usize,
    payload_end: usize,
}

impl BlockArenaReader {
    /// Open and validate the `ArenaSlice` carried by `block_ref`.
    ///
    /// Validation checks the payload bounds, the preceding OMBA v1 header and block id, and the
    /// SHA-256 of the referenced payload. The returned mapping remains valid while the segment
    /// exists and is not truncated or replaced.
    pub fn open(block_ref: &NumericBlockRef) -> Result<Self, BlockArenaError> {
        let (arena_path, offset, byte_len) = match &block_ref.transport {
            BlockTransport::ArenaSlice {
                arena_path,
                offset,
                byte_len,
            } => (PathBuf::from(arena_path), *offset, *byte_len),
            BlockTransport::LocalHttp { .. } => return Err(BlockArenaError::NotArenaSlice),
        };
        if offset < HEADER_LEN || offset % ALIGNMENT != 0 {
            return Err(BlockArenaError::SliceOutOfBounds);
        }
        let record_start = offset - HEADER_LEN;
        if record_start % ALIGNMENT != 0 {
            return Err(BlockArenaError::SliceOutOfBounds);
        }
        let payload_end = offset
            .checked_add(byte_len)
            .ok_or(BlockArenaError::SliceOutOfBounds)?;
        let file = File::open(&arena_path)?;
        // SAFETY: the file is opened read-only and the map is kept alive by this reader. As with
        // every file-backed mapping, callers must not truncate or replace the segment while it is
        // mapped; arena segments are append-only until generation cleanup.
        let mmap = unsafe { Mmap::map(&file)? };
        let map_len = u64::try_from(mmap.len()).map_err(|_| BlockArenaError::SliceOutOfBounds)?;
        if offset > map_len || payload_end > map_len {
            return Err(BlockArenaError::SliceOutOfBounds);
        }
        let header_end = record_start
            .checked_add(HEADER_LEN)
            .ok_or(BlockArenaError::SliceOutOfBounds)?;
        if header_end > map_len {
            return Err(BlockArenaError::SliceOutOfBounds);
        }
        let header_start =
            usize::try_from(record_start).map_err(|_| BlockArenaError::SliceOutOfBounds)?;
        let header_end =
            usize::try_from(header_end).map_err(|_| BlockArenaError::SliceOutOfBounds)?;
        let header = &mmap[header_start..header_end];
        if &header[0..4] != HEADER_MAGIC {
            return Err(BlockArenaError::InvalidHeader("magic"));
        }
        if u16::from_le_bytes([header[4], header[5]]) != HEADER_VERSION {
            return Err(BlockArenaError::InvalidHeader("version"));
        }
        if u16::from_le_bytes([header[6], header[7]]) != 0 {
            return Err(BlockArenaError::InvalidHeader("flags"));
        }
        if header[24..64].iter().any(|byte| *byte != 0) {
            return Err(BlockArenaError::InvalidHeader("reserved bytes"));
        }
        let header_block_id_hash = u64::from_le_bytes(
            header[8..16]
                .try_into()
                .expect("OMBA header hash field has a fixed length"),
        );
        if header_block_id_hash != block_id_hash(&block_ref.block_id) {
            return Err(BlockArenaError::BlockIdMismatch);
        }
        let header_byte_len = u64::from_le_bytes(
            header[16..24]
                .try_into()
                .expect("OMBA header byte length has a fixed length"),
        );
        if header_byte_len != byte_len {
            return Err(BlockArenaError::InvalidHeader("payload length"));
        }
        let payload_start =
            usize::try_from(offset).map_err(|_| BlockArenaError::SliceOutOfBounds)?;
        let payload_end =
            usize::try_from(payload_end).map_err(|_| BlockArenaError::SliceOutOfBounds)?;
        let actual_sha256 = hex::encode(Sha256::digest(&mmap[payload_start..payload_end]));
        if actual_sha256 != block_ref.content_sha256 {
            return Err(BlockArenaError::DigestMismatch);
        }
        Ok(Self {
            path: arena_path,
            mmap,
            payload_start,
            payload_end,
        })
    }

    /// Validated raw payload bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.mmap[self.payload_start..self.payload_end]
    }

    /// Arena file backing this reader.
    pub fn arena_path(&self) -> &Path {
        &self.path
    }
}

fn block_id_hash(block_id: &str) -> u64 {
    let digest = Sha256::digest(block_id.as_bytes());
    u64::from_le_bytes(
        digest[..8]
            .try_into()
            .expect("SHA-256 has an 8-byte prefix"),
    )
}

fn aligned_record_len(payload_len: u64) -> Result<u64, BlockArenaError> {
    let unaligned = HEADER_LEN
        .checked_add(payload_len)
        .ok_or(BlockArenaError::RecordTooLarge)?;
    align_up(unaligned)
}

fn align_up(value: u64) -> Result<u64, BlockArenaError> {
    value
        .checked_add(ALIGNMENT - 1)
        .map(|aligned| aligned / ALIGNMENT * ALIGNMENT)
        .ok_or(BlockArenaError::RecordTooLarge)
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write, path::Path};

    use omo_protocol::{
        data_source::{BlockPixelFormat, GridGeometry, NumericBlockRef, ValueDecoderSpec},
        map::{MapBbox, ValueProvenance},
    };
    use tempfile::tempdir;

    use super::*;

    fn block_ref(
        block_id: &str,
        transport: BlockTransport,
        content_sha256: String,
    ) -> NumericBlockRef {
        NumericBlockRef {
            block_id: block_id.into(),
            source_id: "test_source".into(),
            generation: 7,
            provenance: ValueProvenance::NativeNumeric,
            geometry: GridGeometry::RegularLonLat {
                bbox: MapBbox {
                    lat_min: 0.0,
                    lat_max: 1.0,
                    lon_spans: vec![[0.0, 1.0]],
                },
                width: 1,
                height: 1,
                lat_ascending: true,
            },
            pixel_format: BlockPixelFormat::R32Float,
            decoder: ValueDecoderSpec::IdentityFloat {
                dtype: omo_protocol::data_source::ScalarDtype::F32,
                scale: 1.0,
                offset: 0.0,
                no_data: None,
            },
            transport,
            content_sha256,
        }
    }

    fn append_fixture(
        writer: &mut BlockArenaWriter,
        block_id: &str,
        payload: &[u8],
    ) -> NumericBlockRef {
        let (transport, digest) = writer.append(block_id, payload).unwrap();
        block_ref(block_id, transport, digest)
    }

    fn arena_slice(block_ref: &NumericBlockRef) -> (&str, u64, u64) {
        match &block_ref.transport {
            BlockTransport::ArenaSlice {
                arena_path,
                offset,
                byte_len,
            } => (arena_path, *offset, *byte_len),
            BlockTransport::LocalHttp { .. } => panic!("expected arena slice"),
        }
    }

    #[test]
    fn records_and_payloads_are_64_byte_aligned() {
        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::new(temp.path(), 7).unwrap();
        assert!(writer.active_path().is_none());
        let first = append_fixture(&mut writer, "first", b"one");
        let second = append_fixture(&mut writer, "second", &[2; 64]);
        for block_ref in [&first, &second] {
            let (path, offset, byte_len) = arena_slice(block_ref);
            assert_eq!(offset % ALIGNMENT, 0);
            assert_eq!((offset - HEADER_LEN) % ALIGNMENT, 0);
            assert_eq!(
                Path::new(path).parent().unwrap(),
                temp.path().join("results/g7")
            );
            assert_eq!(
                byte_len as usize,
                BlockArenaReader::open(block_ref).unwrap().bytes().len()
            );
        }
    }

    #[test]
    fn round_trip_writes_exact_omba_v1_header_and_sha256() {
        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::new(temp.path(), 7).unwrap();
        let payload = b"scientific block bytes";
        let block_ref = append_fixture(&mut writer, "block-abc", payload);
        let reader = BlockArenaReader::open(&block_ref).unwrap();
        assert_eq!(reader.bytes(), payload);
        assert_eq!(reader.arena_path(), Path::new(arena_slice(&block_ref).0));
        assert_eq!(
            block_ref.content_sha256,
            hex::encode(Sha256::digest(payload))
        );

        let (path, offset, byte_len) = arena_slice(&block_ref);
        let file = fs::read(path).unwrap();
        let header_start = usize::try_from(offset - HEADER_LEN).unwrap();
        let header = &file[header_start..header_start + HEADER_LEN as usize];
        assert_eq!(&header[0..4], b"OMBA");
        assert_eq!(u16::from_le_bytes([header[4], header[5]]), 1);
        assert_eq!(u16::from_le_bytes([header[6], header[7]]), 0);
        assert_eq!(
            u64::from_le_bytes(header[8..16].try_into().unwrap()),
            block_id_hash("block-abc")
        );
        assert_eq!(
            u64::from_le_bytes(header[16..24].try_into().unwrap()),
            byte_len
        );
        assert!(header[24..64].iter().all(|byte| *byte == 0));
        assert_eq!(
            &file[offset as usize..offset as usize + payload.len()],
            payload
        );
        let record_end = usize::try_from(offset + byte_len).unwrap();
        assert!(file[record_end..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn reader_rejects_out_of_bounds_slices() {
        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::new(temp.path(), 7).unwrap();
        let valid = append_fixture(&mut writer, "bounded", b"payload");
        let (path, _, byte_len) = arena_slice(&valid);
        let mut invalid = valid.clone();
        invalid.transport = BlockTransport::ArenaSlice {
            arena_path: path.into(),
            offset: u64::MAX - 3,
            byte_len,
        };
        assert!(matches!(
            BlockArenaReader::open(&invalid),
            Err(BlockArenaError::SliceOutOfBounds)
        ));
    }

    #[test]
    fn reader_rejects_invalid_headers_and_wrong_block_ids() {
        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::new(temp.path(), 7).unwrap();
        let valid = append_fixture(&mut writer, "header", b"payload");
        let (path, _, _) = arena_slice(&valid);
        drop(writer);
        let mut file = OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(b"NOPE").unwrap();
        drop(file);
        assert!(matches!(
            BlockArenaReader::open(&valid),
            Err(BlockArenaError::InvalidHeader("magic"))
        ));

        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::new(temp.path(), 7).unwrap();
        let valid = append_fixture(&mut writer, "expected-id", b"payload");
        let mut wrong_id = valid;
        wrong_id.block_id = "other-id".into();
        assert!(matches!(
            BlockArenaReader::open(&wrong_id),
            Err(BlockArenaError::BlockIdMismatch)
        ));
    }

    #[test]
    fn reader_rejects_payload_sha256_mismatch() {
        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::new(temp.path(), 7).unwrap();
        let valid = append_fixture(&mut writer, "digest", b"payload");
        let (path, offset, _) = arena_slice(&valid);
        drop(writer);
        let mut file = OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(b"P").unwrap();
        drop(file);
        assert!(matches!(
            BlockArenaReader::open(&valid),
            Err(BlockArenaError::DigestMismatch)
        ));
    }

    #[test]
    fn writer_rotates_before_exceeding_soft_cap_and_keeps_segment_paths() {
        let temp = tempdir().unwrap();
        let mut writer = BlockArenaWriter::with_soft_cap(temp.path(), 7, 128).unwrap();
        let first = append_fixture(&mut writer, "first", b"a"); // aligned record: 128 bytes
        let second = append_fixture(&mut writer, "second", b"b");
        let (first_path, first_offset, _) = arena_slice(&first);
        let (second_path, second_offset, _) = arena_slice(&second);
        assert_eq!(Path::new(first_path).file_name().unwrap(), "blocks.arena");
        assert_eq!(
            Path::new(second_path).file_name().unwrap(),
            "blocks_1.arena"
        );
        assert_eq!(first_offset, HEADER_LEN);
        assert_eq!(second_offset, HEADER_LEN);
        assert!(Path::new(first_path).exists());
        assert_eq!(BlockArenaReader::open(&first).unwrap().bytes(), b"a");
        assert_eq!(BlockArenaReader::open(&second).unwrap().bytes(), b"b");
        assert_eq!(writer.active_path(), Some(Path::new(second_path)));
    }
}
