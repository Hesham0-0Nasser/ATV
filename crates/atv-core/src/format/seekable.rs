//! Format 5's seekable compression (spec "Index and seekable compression"):
//! the tar stream cut into independent zstd frames of [`PIECE_SIZE`] bytes
//! each, followed by a seek table in the standard zstd seekable format, so
//! any piece can be found and unpacked without the ones before it.
//!
//! With compression off the pieces are still zstd frames, made of raw blocks,
//! so one reader handles both.

use std::io::{self, Read, Write};

use sha2::{Digest, Sha256};

use crate::error::AtvError;

/// Tar bytes in each piece. A constant so the size check can change it in
/// one place; the decoder takes the value from the file list, within
/// [`MAX_PIECE_SIZE`].
pub(crate) const PIECE_SIZE: u32 = 4 * 1024 * 1024;
/// The largest piece a reader accepts, which bounds its memory.
pub(crate) const MAX_PIECE_SIZE: u32 = 16 * 1024 * 1024;

const FRAME_MAGIC: u32 = 0xFD2F_B528;
/// The seek table's skippable frame (zstd seekable format).
const SKIPPABLE_MAGIC: u32 = 0x184D_2A5E;
const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;
/// zstd's largest block.
const MAX_BLOCK: usize = 128 * 1024;
/// Room a compressed frame may need beyond its content: zstd's worst case is
/// well under this for any piece up to [`MAX_PIECE_SIZE`].
const FRAME_OVERHEAD: usize = 512 * 1024;
/// Seek table entry: compressed size, unpacked size (no checksums).
const ENTRY_LEN: usize = 8;
const FOOTER_LEN: usize = 9;

/// One piece's sizes, as the seek table records them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Piece {
    pub compressed: u32,
    pub unpacked: u32,
}

/// A raw (uncompressed) zstd frame holding `data`: single segment, content
/// size in 8 bytes, raw blocks of up to 128 KiB, no checksum.
fn raw_frame(data: &[u8]) -> Vec<u8> {
    let blocks = data.len().div_ceil(MAX_BLOCK).max(1);
    let mut frame = Vec::with_capacity(4 + 1 + 8 + blocks * 3 + data.len());
    frame.extend_from_slice(&FRAME_MAGIC.to_le_bytes());
    // Frame header descriptor: 8-byte content size (0b11 << 6), single segment.
    frame.push(0b1110_0000);
    frame.extend_from_slice(&(data.len() as u64).to_le_bytes());
    let mut chunks: Vec<&[u8]> = data.chunks(MAX_BLOCK).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    let count = chunks.len();
    for (at, chunk) in chunks.into_iter().enumerate() {
        let last = u32::from(at + 1 == count);
        // Block header: last flag, type 0 (raw), size.
        let header = last | ((chunk.len() as u32) << 3);
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(chunk);
    }
    frame
}

/// The seek table as a zstd skippable frame.
pub(crate) fn seek_table(pieces: &[Piece]) -> Vec<u8> {
    let content = pieces.len() * ENTRY_LEN + FOOTER_LEN;
    let mut table = Vec::with_capacity(8 + content);
    table.extend_from_slice(&SKIPPABLE_MAGIC.to_le_bytes());
    table.extend_from_slice(&(content as u32).to_le_bytes());
    for piece in pieces {
        table.extend_from_slice(&piece.compressed.to_le_bytes());
        table.extend_from_slice(&piece.unpacked.to_le_bytes());
    }
    table.extend_from_slice(&(pieces.len() as u32).to_le_bytes());
    table.push(0); // descriptor: no checksums in the table
    table.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());
    table
}

/// Read a seek table and check it against the tar it describes (spec
/// "Strict parsing"): a piece over `piece_size`, a piece other than the last
/// that is not exactly `piece_size`, or sizes that don't add up to `tar_len`
/// mean the video is corrupt.
pub(crate) fn parse_seek_table(
    table: &[u8],
    piece_size: u32,
    tar_len: u64,
) -> Result<Vec<Piece>, AtvError> {
    let corrupt = || AtvError::Corrupt;
    if table.len() < 8 + FOOTER_LEN
        || u32::from_le_bytes(table[..4].try_into().map_err(|_| corrupt())?) != SKIPPABLE_MAGIC
        || u32::from_le_bytes(table[4..8].try_into().map_err(|_| corrupt())?) as usize
            != table.len() - 8
    {
        return Err(corrupt());
    }
    let footer = &table[table.len() - FOOTER_LEN..];
    let count = u32::from_le_bytes(footer[..4].try_into().map_err(|_| corrupt())?) as usize;
    if footer[4] != 0
        || u32::from_le_bytes(footer[5..9].try_into().map_err(|_| corrupt())?) != SEEKABLE_MAGIC
        || count.checked_mul(ENTRY_LEN) != Some(table.len() - 8 - FOOTER_LEN)
    {
        return Err(corrupt());
    }
    let mut pieces = Vec::with_capacity(count);
    let mut total = 0u64;
    for (at, entry) in table[8..8 + count * ENTRY_LEN]
        .chunks_exact(ENTRY_LEN)
        .enumerate()
    {
        let piece = Piece {
            compressed: u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]),
            unpacked: u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]),
        };
        let last = at + 1 == count;
        if piece.unpacked > piece_size
            || (!last && piece.unpacked != piece_size)
            || piece.unpacked == 0
            || piece.compressed == 0
        {
            return Err(corrupt());
        }
        total += u64::from(piece.unpacked);
        pieces.push(piece);
    }
    if total != tar_len {
        return Err(corrupt());
    }
    Ok(pieces)
}

/// Where each piece starts in Z (compressed) and in the tar (unpacked).
pub(crate) fn offsets(pieces: &[Piece]) -> Vec<(u64, u64)> {
    let mut compressed = 0u64;
    let mut unpacked = 0u64;
    pieces
        .iter()
        .map(|piece| {
            let at = (compressed, unpacked);
            compressed += u64::from(piece.compressed);
            unpacked += u64::from(piece.unpacked);
            at
        })
        .collect()
}

/// Takes the tar stream and writes it to `inner` as pieces.
pub(crate) struct PieceWriter<W: Write> {
    inner: W,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    piece_size: usize,
    buffer: Vec<u8>,
    pieces: Vec<Piece>,
}

impl<W: Write> PieceWriter<W> {
    /// `level` compresses each piece; `None` stores them as they are.
    pub(crate) fn new(inner: W, level: Option<i32>, piece_size: u32) -> io::Result<Self> {
        let compressor = match level {
            Some(level) => {
                let mut compressor = zstd::bulk::Compressor::new(level)?;
                compressor.set_parameter(zstd::stream::raw::CParameter::ChecksumFlag(true))?;
                compressor.set_parameter(zstd::stream::raw::CParameter::ContentSizeFlag(true))?;
                Some(compressor)
            }
            None => None,
        };
        let piece_size = piece_size as usize;
        Ok(PieceWriter {
            inner,
            compressor,
            piece_size,
            buffer: Vec::with_capacity(piece_size),
            pieces: Vec::new(),
        })
    }

    fn flush_piece(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let frame = match self.compressor.as_mut() {
            Some(compressor) => compressor.compress(&self.buffer)?,
            None => raw_frame(&self.buffer),
        };
        self.inner.write_all(&frame)?;
        self.pieces.push(Piece {
            compressed: u32::try_from(frame.len()).map_err(io::Error::other)?,
            unpacked: self.buffer.len() as u32,
        });
        self.buffer.clear();
        Ok(())
    }

    /// Write the last piece and the seek table. Returns the inner writer,
    /// the pieces, the seek table, and the length of Z.
    pub(crate) fn finish(mut self) -> io::Result<(W, Vec<Piece>, Vec<u8>, u64)> {
        self.flush_piece()?;
        let table = seek_table(&self.pieces);
        self.inner.write_all(&table)?;
        let z_len = self
            .pieces
            .iter()
            .map(|piece| u64::from(piece.compressed))
            .sum::<u64>()
            + table.len() as u64;
        Ok((self.inner, self.pieces, table, z_len))
    }
}

impl<W: Write> Write for PieceWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = self.piece_size - self.buffer.len();
        let count = room.min(data.len());
        self.buffer.extend_from_slice(&data[..count]);
        if self.buffer.len() == self.piece_size {
            self.flush_piece()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What the next frame in Z turned out to be.
pub(crate) enum Next {
    /// A data frame, whole.
    Piece(Vec<u8>),
    /// The seek table, whole: Z ends here.
    Table(Vec<u8>),
}

fn read_exact_or_corrupt(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<()> {
    reader.read_exact(buffer)
}

/// Read the next frame of Z from `reader` by walking its block headers, so
/// nothing after Z is read. `max_unpacked` bounds the frame's size. A frame
/// that is not what ATV writes gives `Corrupt` through `fail`.
pub(crate) fn next_frame(
    reader: &mut impl Read,
    max_unpacked: usize,
    fail: &dyn Fn(AtvError) -> io::Error,
) -> io::Result<Next> {
    let mut magic = [0u8; 4];
    read_exact_or_corrupt(reader, &mut magic)?;
    let max_frame = max_unpacked + FRAME_OVERHEAD;
    match u32::from_le_bytes(magic) {
        FRAME_MAGIC => {}
        SKIPPABLE_MAGIC => {
            let mut size = [0u8; 4];
            read_exact_or_corrupt(reader, &mut size)?;
            let size = u32::from_le_bytes(size) as usize;
            // The table has 8 bytes per piece; a piece is at least 1 byte of tar.
            if size > max_frame.max(64 * 1024 * 1024) {
                return Err(fail(AtvError::Corrupt));
            }
            let mut table = Vec::with_capacity(8 + size);
            table.extend_from_slice(&magic);
            table.extend_from_slice(&(size as u32).to_le_bytes());
            table.resize(8 + size, 0);
            read_exact_or_corrupt(reader, &mut table[8..])?;
            return Ok(Next::Table(table));
        }
        _ => return Err(fail(AtvError::Corrupt)),
    }
    let mut frame = Vec::with_capacity(64 * 1024);
    frame.extend_from_slice(&magic);
    let mut descriptor = [0u8; 1];
    read_exact_or_corrupt(reader, &mut descriptor)?;
    let descriptor = descriptor[0];
    frame.push(descriptor);
    let size_flag = descriptor >> 6;
    let single_segment = descriptor & 0b0010_0000 != 0;
    let checksum = descriptor & 0b0000_0100 != 0;
    let dictionary = descriptor & 0b11;
    if descriptor & 0b0001_1000 != 0 || dictionary != 0 {
        // Reserved bits, or a dictionary ATV never uses.
        return Err(fail(AtvError::Corrupt));
    }
    let window = usize::from(!single_segment);
    let size_len = match (size_flag, single_segment) {
        (0, true) => 1,
        (0, false) => 0,
        (1, _) => 2,
        (2, _) => 4,
        _ => 8,
    };
    let mut rest = vec![0u8; window + size_len];
    read_exact_or_corrupt(reader, &mut rest)?;
    frame.extend_from_slice(&rest);
    loop {
        let mut header = [0u8; 3];
        read_exact_or_corrupt(reader, &mut header)?;
        frame.extend_from_slice(&header);
        let value = u32::from_le_bytes([header[0], header[1], header[2], 0]);
        let last = value & 1 != 0;
        let size = (value >> 3) as usize;
        let content = match (value >> 1) & 0b11 {
            0 | 2 => size,
            1 => 1, // RLE: one byte repeated
            _ => return Err(fail(AtvError::Corrupt)),
        };
        if size > MAX_BLOCK || frame.len() + content > max_frame {
            return Err(fail(AtvError::Corrupt));
        }
        let start = frame.len();
        frame.resize(start + content, 0);
        read_exact_or_corrupt(reader, &mut frame[start..])?;
        if last {
            break;
        }
    }
    if checksum {
        let mut sum = [0u8; 4];
        read_exact_or_corrupt(reader, &mut sum)?;
        frame.extend_from_slice(&sum);
    }
    Ok(Next::Piece(frame))
}

/// Unpack one piece. Its checksum, when it has one, is checked by zstd.
pub(crate) fn unpack(
    decompressor: &mut zstd::bulk::Decompressor<'static>,
    frame: &[u8],
    max_unpacked: usize,
) -> Result<Vec<u8>, AtvError> {
    decompressor
        .decompress(frame, max_unpacked)
        .map_err(|_| AtvError::Corrupt)
}

/// Reads Z from the body and gives back the tar stream, piece by piece. It
/// stops at the seek table, leaving the rest of the body unread, and keeps
/// what it saw so the table can be checked against it.
pub(crate) struct PieceReader<'f, R: Read> {
    inner: R,
    decompressor: zstd::bulk::Decompressor<'static>,
    max_unpacked: usize,
    current: Vec<u8>,
    position: usize,
    seen: Vec<Piece>,
    table: Option<Vec<u8>>,
    z_len: u64,
    fail: &'f dyn Fn(AtvError) -> io::Error,
}

impl<'f, R: Read> PieceReader<'f, R> {
    pub(crate) fn new(inner: R, fail: &'f dyn Fn(AtvError) -> io::Error) -> io::Result<Self> {
        Ok(PieceReader {
            inner,
            decompressor: zstd::bulk::Decompressor::new()?,
            max_unpacked: MAX_PIECE_SIZE as usize,
            current: Vec::new(),
            position: 0,
            seen: Vec::new(),
            table: None,
            z_len: 0,
            fail,
        })
    }

    /// After the tar has been read to its end: the pieces seen, the seek
    /// table, the length of Z, and the reader, positioned after Z.
    pub(crate) fn finish(mut self) -> io::Result<(Vec<Piece>, Vec<u8>, u64, R)> {
        io::copy(&mut self, &mut io::sink())?;
        let table = self
            .table
            .take()
            .ok_or_else(|| (self.fail)(AtvError::Corrupt))?;
        Ok((self.seen, table, self.z_len, self.inner))
    }
}

impl<R: Read> Read for PieceReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.position == self.current.len() {
            if self.table.is_some() {
                return Ok(0);
            }
            match next_frame(&mut self.inner, self.max_unpacked, self.fail)? {
                Next::Piece(frame) => {
                    let unpacked = unpack(&mut self.decompressor, &frame, self.max_unpacked)
                        .map_err(|error| (self.fail)(error))?;
                    if unpacked.is_empty() {
                        return Err((self.fail)(AtvError::Corrupt));
                    }
                    self.z_len += frame.len() as u64;
                    self.seen.push(Piece {
                        compressed: frame.len() as u32,
                        unpacked: unpacked.len() as u32,
                    });
                    self.current = unpacked;
                    self.position = 0;
                }
                Next::Table(table) => {
                    self.z_len += table.len() as u64;
                    self.table = Some(table);
                    self.current.clear();
                    self.position = 0;
                    return Ok(0);
                }
            }
        }
        let count = out.len().min(self.current.len() - self.position);
        out[..count].copy_from_slice(&self.current[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

/// SHA-256 of a seek table, as the file list records it.
pub(crate) fn table_hash(table: &[u8]) -> [u8; 32] {
    Sha256::digest(table).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::noise;

    fn corrupt_io(error: AtvError) -> io::Error {
        io::Error::other(error.to_string())
    }

    fn pack(data: &[u8], level: Option<i32>, piece: u32) -> (Vec<u8>, Vec<Piece>, Vec<u8>, u64) {
        let mut writer = PieceWriter::new(Vec::new(), level, piece).unwrap();
        writer.write_all(data).unwrap();
        writer.finish().unwrap()
    }

    fn unpack_all(z: &[u8]) -> (Vec<u8>, Vec<Piece>, Vec<u8>, u64, usize) {
        let mut reader = PieceReader::new(z, &corrupt_io).unwrap();
        let mut tar = Vec::new();
        reader.read_to_end(&mut tar).unwrap();
        let (seen, table, z_len, rest) = reader.finish().unwrap();
        (tar, seen, table, z_len, rest.len())
    }

    #[test]
    fn compressed_and_raw_pieces_round_trip_and_stop_at_the_table() {
        let mut data = noise(300_000, 7);
        data.extend(std::iter::repeat_n(b'a', 200_000));
        for level in [Some(3), None] {
            let (mut z, pieces, table, z_len) = pack(&data, level, 128 * 1024);
            assert_eq!(z_len, z.len() as u64);
            assert_eq!(pieces.len(), 4);
            assert_eq!(
                parse_seek_table(&table, 128 * 1024, data.len() as u64).unwrap(),
                pieces
            );
            // Bytes after Z (the file list, signature and trailer) stay unread.
            z.extend_from_slice(b"after");
            let (tar, seen, read_table, read_len, left) = unpack_all(&z);
            assert_eq!(tar, data);
            assert_eq!(seen, pieces);
            assert_eq!(read_table, table);
            assert_eq!(read_len, z_len);
            assert_eq!(left, 5);
            // Any piece unpacks on its own.
            let at = offsets(&pieces)[2];
            let frame = &z[at.0 as usize..at.0 as usize + pieces[2].compressed as usize];
            let mut decompressor = zstd::bulk::Decompressor::new().unwrap();
            let piece = unpack(&mut decompressor, frame, 128 * 1024).unwrap();
            assert_eq!(piece, &data[at.1 as usize..at.1 as usize + piece.len()]);
        }
    }

    #[test]
    fn a_raw_frame_is_a_valid_zstd_frame() {
        for len in [0usize, 1, MAX_BLOCK, MAX_BLOCK + 1, 3 * MAX_BLOCK + 17] {
            let data = noise(len, 3);
            let frame = raw_frame(&data);
            assert_eq!(zstd::decode_all(&frame[..]).unwrap(), data, "{len}");
        }
    }

    #[test]
    fn a_damaged_piece_or_table_is_corrupt() {
        let data = noise(200_000, 9);
        let (z, pieces, table, _) = pack(&data, Some(3), 64 * 1024);
        let mut flipped = z.clone();
        flipped[100] ^= 1;
        let mut reader = PieceReader::new(&flipped[..], &corrupt_io).unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
        assert!(parse_seek_table(&table, 64 * 1024, data.len() as u64 + 1).is_err());
        assert!(parse_seek_table(&table, 32 * 1024, data.len() as u64).is_err());
        let mut short_middle = pieces.clone();
        short_middle[0].unpacked -= 1;
        short_middle[3].unpacked += 1;
        assert!(
            parse_seek_table(&seek_table(&short_middle), 64 * 1024, data.len() as u64).is_err()
        );
        let mut bad_magic = table.clone();
        let end = bad_magic.len() - 1;
        bad_magic[end] ^= 1;
        assert!(parse_seek_table(&bad_magic, 64 * 1024, data.len() as u64).is_err());
    }
}
