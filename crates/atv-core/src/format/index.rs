//! Format 5's file list and trailer (spec "Index and seekable compression").
//!
//! The body ends with: Z (the tar as pieces, then the seek table), the file
//! list (this index record, zstd-compressed), the signature if any, and a
//! 64-byte trailer that says where each part starts. All integers are
//! little-endian.

use sha2::{Digest, Sha256};

use crate::error::AtvError;

const INDEX_MAGIC: &[u8; 7] = b"ATVIDX1";
const TRAILER_MAGIC: &[u8; 8] = b"ATV5TAIL";
/// Bytes in the trailer.
pub(crate) const TRAILER_LEN: usize = 64;
/// Bytes before the first entry.
const HEAD_LEN: usize = 7 + 4 + 8 + 32 + 4 + 32;
/// Bytes of an entry besides its path.
const ENTRY_FIXED_LEN: usize = 1 + 2 + 8 + 8 + 8 + 8 + 32 + 4;
/// Limits a reader holds a file list to (spec "Strict parsing").
pub(crate) const MAX_ENTRIES: usize = 10_000_000;
pub(crate) const MAX_INDEX_LEN: usize = 256 * 1024 * 1024;
pub(crate) const MAX_PATH_LEN: usize = 4096;
/// `duplicate_of` of an entry that is not a duplicate.
pub(crate) const NOT_A_DUPLICATE: u32 = u32::MAX;

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
    /// A file whose content is the same as an earlier one, stored once.
    Duplicate,
}

impl EntryKind {
    fn to_byte(self) -> u8 {
        match self {
            EntryKind::File => 0,
            EntryKind::Folder => 1,
            EntryKind::Duplicate => 2,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(EntryKind::File),
            1 => Some(EntryKind::Folder),
            2 => Some(EntryKind::Duplicate),
            _ => None,
        }
    }
}

/// One file or folder in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub kind: EntryKind,
    /// Relative path with `/` between parts.
    pub path: String,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: i64,
    /// Where its tar header starts.
    pub header_offset: u64,
    /// Where its content starts in the tar. A duplicate points at the
    /// original's content.
    pub data_offset: u64,
    /// SHA-256 of the content; zero for folders.
    pub sha256: [u8; 32],
    /// For a duplicate, the entry it repeats; otherwise [`NOT_A_DUPLICATE`].
    pub duplicate_of: u32,
}

/// The whole file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Index {
    pub tar_len: u64,
    pub tar_sha256: [u8; 32],
    pub piece_size: u32,
    pub table_sha256: [u8; 32],
    pub entries: Vec<Entry>,
}

impl Index {
    /// The index record, before compression.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let paths: usize = self.entries.iter().map(|entry| entry.path.len()).sum();
        let mut out = Vec::with_capacity(HEAD_LEN + self.entries.len() * ENTRY_FIXED_LEN + paths);
        out.extend_from_slice(INDEX_MAGIC);
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.tar_len.to_le_bytes());
        out.extend_from_slice(&self.tar_sha256);
        out.extend_from_slice(&self.piece_size.to_le_bytes());
        out.extend_from_slice(&self.table_sha256);
        for entry in &self.entries {
            out.push(entry.kind.to_byte());
            out.extend_from_slice(&(entry.path.len() as u16).to_le_bytes());
            out.extend_from_slice(entry.path.as_bytes());
            out.extend_from_slice(&entry.size.to_le_bytes());
            out.extend_from_slice(&entry.modified.to_le_bytes());
            out.extend_from_slice(&entry.header_offset.to_le_bytes());
            out.extend_from_slice(&entry.data_offset.to_le_bytes());
            out.extend_from_slice(&entry.sha256);
            out.extend_from_slice(&entry.duplicate_of.to_le_bytes());
        }
        out
    }

    /// Parse an index record and check everything a writer guarantees
    /// (spec "Strict parsing"). Anything else is `Corrupt`.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Index, AtvError> {
        let mut reader = Cursor { bytes, at: 0 };
        if reader.take(7)? != INDEX_MAGIC {
            return Err(AtvError::Corrupt);
        }
        let count = reader.u32()? as usize;
        let tar_len = reader.u64()?;
        let tar_sha256 = reader.hash()?;
        let piece_size = reader.u32()?;
        let table_sha256 = reader.hash()?;
        if count > MAX_ENTRIES
            || piece_size == 0
            || piece_size > crate::format::MAX_PIECE_SIZE
            || count.saturating_mul(ENTRY_FIXED_LEN) > bytes.len()
        {
            return Err(AtvError::Corrupt);
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = EntryKind::from_byte(reader.u8()?).ok_or(AtvError::Corrupt)?;
            let path_len = usize::from(reader.u16()?);
            let path = std::str::from_utf8(reader.take(path_len)?)
                .map_err(|_| AtvError::Corrupt)?
                .to_owned();
            entries.push(Entry {
                kind,
                path,
                size: reader.u64()?,
                modified: reader.i64()?,
                header_offset: reader.u64()?,
                data_offset: reader.u64()?,
                sha256: reader.hash()?,
                duplicate_of: reader.u32()?,
            });
        }
        if reader.at != bytes.len() {
            return Err(AtvError::Corrupt);
        }
        let index = Index {
            tar_len,
            tar_sha256,
            piece_size,
            table_sha256,
            entries,
        };
        index.check()?;
        Ok(index)
    }

    /// Paths are plain and relative, every range lies inside the tar, files
    /// don't overlap and come in tar order, and a duplicate points back to
    /// an earlier file with the same size and content.
    fn check(&self) -> Result<(), AtvError> {
        let mut end_of_last = 0u64;
        let mut last_header = None;
        for (at, entry) in self.entries.iter().enumerate() {
            if !plain_path(&entry.path) {
                return Err(AtvError::Corrupt);
            }
            if last_header.is_some_and(|last| entry.header_offset <= last)
                || entry.header_offset >= self.tar_len
            {
                return Err(AtvError::Corrupt);
            }
            last_header = Some(entry.header_offset);
            match entry.kind {
                EntryKind::Folder => {
                    if entry.size != 0
                        || entry.sha256 != [0; 32]
                        || entry.duplicate_of != NOT_A_DUPLICATE
                    {
                        return Err(AtvError::Corrupt);
                    }
                }
                EntryKind::File => {
                    let end = entry
                        .data_offset
                        .checked_add(entry.size)
                        .ok_or(AtvError::Corrupt)?;
                    if entry.duplicate_of != NOT_A_DUPLICATE
                        || entry.data_offset <= entry.header_offset
                        || entry.data_offset < end_of_last
                        || end > self.tar_len
                    {
                        return Err(AtvError::Corrupt);
                    }
                    end_of_last = end;
                }
                EntryKind::Duplicate => {
                    let original = usize::try_from(entry.duplicate_of)
                        .ok()
                        .filter(|&original| original < at)
                        .and_then(|original| self.entries.get(original))
                        .ok_or(AtvError::Corrupt)?;
                    if original.kind != EntryKind::File
                        || original.size != entry.size
                        || original.data_offset != entry.data_offset
                        || original.sha256 != entry.sha256
                    {
                        return Err(AtvError::Corrupt);
                    }
                }
            }
        }
        Ok(())
    }
}

/// A path ATV writes: relative, `/` between non-empty parts, no `.` or `..`,
/// no backslash or NUL, at most 4,096 bytes.
fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_LEN
        && !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], AtvError> {
        let end = self.at.checked_add(len).ok_or(AtvError::Corrupt)?;
        let part = self.bytes.get(self.at..end).ok_or(AtvError::Corrupt)?;
        self.at = end;
        Ok(part)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], AtvError> {
        self.take(N)?.try_into().map_err(|_| AtvError::Corrupt)
    }

    fn u8(&mut self) -> Result<u8, AtvError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, AtvError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, AtvError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, AtvError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn i64(&mut self) -> Result<i64, AtvError> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn hash(&mut self) -> Result<[u8; 32], AtvError> {
        self.array()
    }
}

/// Compress the index record for the body.
#[cfg(feature = "native")]
pub(crate) fn pack(record: &[u8]) -> Result<Vec<u8>, AtvError> {
    zstd::bulk::compress(record, 3).map_err(AtvError::Io)
}

/// Unpack the body's file list, refusing anything over [`MAX_INDEX_LEN`].
#[cfg(feature = "native")]
pub(crate) fn unpack(packed: &[u8]) -> Result<Vec<u8>, AtvError> {
    zstd::bulk::Decompressor::new()
        .map_err(AtvError::Io)?
        .decompress(packed, MAX_INDEX_LEN)
        .map_err(|_| AtvError::Corrupt)
}

/// SHA-256 of the index record (before compression): what the trailer and
/// the signature carry.
pub(crate) fn record_hash(record: &[u8]) -> [u8; 32] {
    Sha256::digest(record).into()
}

/// The fixed trailer at the end of the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Trailer {
    pub z_len: u64,
    pub index_len: u32,
    pub signature_len: u32,
    pub index_sha256: [u8; 32],
}

impl Trailer {
    pub(crate) fn to_bytes(self) -> [u8; TRAILER_LEN] {
        let mut out = [0u8; TRAILER_LEN];
        out[..8].copy_from_slice(TRAILER_MAGIC);
        out[8..16].copy_from_slice(&self.z_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.index_len.to_le_bytes());
        out[20..24].copy_from_slice(&self.signature_len.to_le_bytes());
        out[24..56].copy_from_slice(&self.index_sha256);
        out
    }

    /// Parse the trailer of a body of `body_len` bytes. Wrong magic, nonzero
    /// reserved bytes, a signature length that the header doesn't call for,
    /// or lengths that don't add up to the body: `Corrupt`.
    pub(crate) fn from_bytes(
        bytes: &[u8],
        body_len: u64,
        signature_len: usize,
    ) -> Result<Trailer, AtvError> {
        let bytes: &[u8; TRAILER_LEN] = bytes.try_into().map_err(|_| AtvError::Corrupt)?;
        if &bytes[..8] != TRAILER_MAGIC || bytes[56..] != [0u8; 8] {
            return Err(AtvError::Corrupt);
        }
        let mut reader = Cursor {
            bytes: &bytes[8..56],
            at: 0,
        };
        let trailer = Trailer {
            z_len: reader.u64()?,
            index_len: reader.u32()?,
            signature_len: reader.u32()?,
            index_sha256: reader.hash()?,
        };
        let total = trailer
            .z_len
            .checked_add(u64::from(trailer.index_len))
            .and_then(|sum| sum.checked_add(u64::from(trailer.signature_len)))
            .and_then(|sum| sum.checked_add(TRAILER_LEN as u64));
        if total != Some(body_len)
            || trailer.signature_len as usize != signature_len
            || trailer.index_len == 0
            || trailer.z_len == 0
        {
            return Err(AtvError::Corrupt);
        }
        Ok(trailer)
    }

    /// Bytes from the start of the file list to the end of the body.
    pub(crate) fn tail_len(&self) -> u64 {
        u64::from(self.index_len) + u64::from(self.signature_len) + TRAILER_LEN as u64
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn three_files() -> Index {
        let entry = |kind, path: &str, size, header, data, fill: u8, dup| Entry {
            kind,
            path: path.to_owned(),
            size,
            modified: 1_765_800_000,
            header_offset: header,
            data_offset: data,
            sha256: [fill; 32],
            duplicate_of: dup,
        };
        Index {
            tar_len: 5_120,
            tar_sha256: [1; 32],
            piece_size: 4 * 1024 * 1024,
            table_sha256: [2; 32],
            entries: vec![
                entry(EntryKind::Folder, "docs", 0, 0, 512, 0, NOT_A_DUPLICATE),
                entry(
                    EntryKind::File,
                    "docs/a.txt",
                    5,
                    512,
                    1_024,
                    7,
                    NOT_A_DUPLICATE,
                ),
                entry(
                    EntryKind::File,
                    "docs/b.pdf",
                    900,
                    1_536,
                    2_048,
                    8,
                    NOT_A_DUPLICATE,
                ),
                entry(
                    EntryKind::Duplicate,
                    "docs/copy of a.txt",
                    5,
                    3_072,
                    1_024,
                    7,
                    1,
                ),
            ],
        }
    }

    #[test]
    fn an_index_round_trips() {
        let index = three_files();
        let bytes = index.to_bytes();
        assert_eq!(&bytes[..7], b"ATVIDX1");
        assert_eq!(Index::from_bytes(&bytes).unwrap(), index);
        let packed = pack(&bytes).unwrap();
        assert_eq!(unpack(&packed).unwrap(), bytes);
    }

    #[test]
    fn strict_parsing_refuses_what_a_writer_never_makes() {
        type Edit = Box<dyn Fn(&mut Index)>;
        let edits: Vec<Edit> = vec![
            Box::new(|index| index.entries[1].path = "/etc/passwd".into()),
            Box::new(|index| index.entries[1].path = "docs/../../x".into()),
            Box::new(|index| index.entries[1].path = "docs//x".into()),
            Box::new(|index| index.entries[1].path = "a\\b".into()),
            Box::new(|index| index.entries[1].path = "x".repeat(4_097)),
            Box::new(|index| index.entries[2].size = 10_000),
            Box::new(|index| index.entries[2].data_offset = 1_025),
            Box::new(|index| index.entries[3].duplicate_of = 3),
            Box::new(|index| index.entries[3].duplicate_of = 0),
            Box::new(|index| index.entries[3].sha256 = [9; 32]),
            Box::new(|index| index.entries[0].size = 1),
            Box::new(|index| index.entries[2].header_offset = 100),
            Box::new(|index| index.piece_size = 0),
        ];
        for (at, edit) in edits.iter().enumerate() {
            let mut index = three_files();
            edit(&mut index);
            assert!(
                matches!(Index::from_bytes(&index.to_bytes()), Err(AtvError::Corrupt)),
                "edit {at}"
            );
        }
        let mut bytes = three_files().to_bytes();
        bytes.push(0);
        assert!(Index::from_bytes(&bytes).is_err());
        let mut bytes = three_files().to_bytes();
        bytes[7..11].copy_from_slice(&(MAX_ENTRIES as u32 + 1).to_le_bytes());
        assert!(Index::from_bytes(&bytes).is_err());
    }

    #[test]
    fn the_trailer_must_fit_the_body() {
        let trailer = Trailer {
            z_len: 1_000,
            index_len: 200,
            signature_len: 0,
            index_sha256: [5; 32],
        };
        let bytes = trailer.to_bytes();
        assert_eq!(&bytes[..8], b"ATV5TAIL");
        assert_eq!(Trailer::from_bytes(&bytes, 1_264, 0).unwrap(), trailer);
        assert!(Trailer::from_bytes(&bytes, 1_265, 0).is_err());
        assert!(Trailer::from_bytes(&bytes, 1_264, 8_979).is_err());
        let mut bad = bytes;
        bad[60] = 1;
        assert!(Trailer::from_bytes(&bad, 1_264, 0).is_err());
        let mut bad = bytes;
        bad[0] = b'X';
        assert!(Trailer::from_bytes(&bad, 1_264, 0).is_err());
        assert!(Trailer::from_bytes(&bytes[..63], 1_264, 0).is_err());
    }
}
