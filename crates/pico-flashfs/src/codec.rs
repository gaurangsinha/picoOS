use pico_hal_traits::{
    FlashDevice, HalError, FLASH_ERASED_BYTE, FLASH_PAGE_SIZE, FLASH_SECTOR_SIZE,
};

use crate::crc32::crc32;

/// Flash erase sector size in bytes (4 KiB).
pub const SECTOR_SIZE: usize = FLASH_SECTOR_SIZE;

/// Flash program page size in bytes (256 B).
pub const PAGE_SIZE: usize = FLASH_PAGE_SIZE;

/// Number of 256 B pages inside each 4 KiB erase sector.
pub const PAGES_PER_SECTOR: usize = SECTOR_SIZE / PAGE_SIZE;

/// Size in bytes of the binary sector header at page 0 of each sector.
pub const SECTOR_HEADER_SIZE: usize = 16;

/// Byte offset inside a sector where page-aligned log records start (page 1).
pub const SECTOR_DATA_OFFSET: usize = PAGE_SIZE;

/// Maximum bytes available for log records inside a single 4 KiB sector.
pub const MAX_SECTOR_RECORD_BYTES: usize = SECTOR_SIZE - SECTOR_DATA_OFFSET;

/// Fixed binary header size preceding `path` + `data` in a log record.
pub const RECORD_HEADER_SIZE: usize = 15;

/// Trailing CRC32 size in bytes of a log record.
pub const RECORD_CRC_SIZE: usize = 4;

/// Total non-payload overhead per log record (`header + crc32`).
pub const RECORD_OVERHEAD: usize = RECORD_HEADER_SIZE + RECORD_CRC_SIZE;

/// Maximum UTF-8 relative path length stored inside a `pico-flashfs` record.
pub const MAX_PATH_LEN: usize = 128;

/// Little-endian sector header magic (`"PFSH"`).
pub const SECTOR_MAGIC: u32 = 0x5046_5348;

/// Little-endian log record magic (`"PFRC"`).
pub const RECORD_MAGIC: u32 = 0x5046_5243;

/// Typed errors returned by `pico-flashfs` codecs and storage operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashFsError {
    Hal(HalError),
    Erased,
    InvalidMagic,
    CorruptCrc,
    InvalidKind,
    InvalidPath,
    InvalidLength,
    BufferTooSmall,
    NotFound,
    AlreadyExists,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    NoSpace,
    Unformatted,
}

impl From<HalError> for FlashFsError {
    fn from(err: HalError) -> Self {
        Self::Hal(err)
    }
}

impl FlashFsError {
    /// Returns a concise ASCII description suitable for shell and VFS diagnostics.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hal(err) => err.as_str(),
            Self::Erased => "erased flash slot",
            Self::InvalidMagic => "invalid flash magic",
            Self::CorruptCrc => "crc mismatch",
            Self::InvalidKind => "invalid record kind",
            Self::InvalidPath => "invalid flashfs path",
            Self::InvalidLength => "invalid record length",
            Self::BufferTooSmall => "buffer too small",
            Self::NotFound => "not found",
            Self::AlreadyExists => "already exists",
            Self::NotADirectory => "not a directory",
            Self::IsADirectory => "is a directory",
            Self::DirectoryNotEmpty => "directory not empty",
            Self::NoSpace => "no space left",
            Self::Unformatted => "flashfs not formatted",
        }
    }
}

/// Returns true when every byte in `bytes` matches the erased NOR flash state (`0xFF`).
pub fn is_erased(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == FLASH_ERASED_BYTE)
}

/// Rounds `len` up to the next `PAGE_SIZE` boundary, returning `None` on overflow.
pub fn align_up_page(len: usize) -> Option<usize> {
    let rem = len % PAGE_SIZE;
    if rem == 0 {
        Some(len)
    } else {
        len.checked_add(PAGE_SIZE - rem)
    }
}

/// Validates a relative POSIX-like path inside `/etc` (`"www/index.html"`, no leading `/`, no `.`/`..`).
pub fn validate_rel_path(path: &str) -> Result<(), FlashFsError> {
    if path.is_empty() || path.len() > MAX_PATH_LEN {
        return Err(FlashFsError::InvalidPath);
    }
    if path.as_bytes().contains(&b'\0') {
        return Err(FlashFsError::InvalidPath);
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(FlashFsError::InvalidPath);
    }
    for seg in path.split('/') {
        let dot_seg = seg == "." || seg == "..";
        if seg.is_empty() || dot_seg {
            return Err(FlashFsError::InvalidPath);
        }
    }
    Ok(())
}

/// Decoded 16-byte header stored at offset 0 of every active 4 KiB flash sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorHeader {
    pub erase_gen: u32,
    pub sector_seq: u32,
}

impl SectorHeader {
    /// Encodes the 16-byte header with its CRC32 into a `0xFF`-padded 256 B flash page.
    pub fn encode_page(&self, page_out: &mut [u8; PAGE_SIZE]) {
        page_out.fill(FLASH_ERASED_BYTE);
        write_u32_at(page_out, 0, SECTOR_MAGIC);
        write_u32_at(page_out, 4, self.erase_gen);
        write_u32_at(page_out, 8, self.sector_seq);
        let sum = crc32(page_out.get(..12).unwrap_or(&[]));
        write_u32_at(page_out, 12, sum);
    }

    /// Validates and decodes a 16-byte sector header from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, FlashFsError> {
        if bytes.len() < SECTOR_HEADER_SIZE {
            return Err(FlashFsError::BufferTooSmall);
        }
        let hdr = bytes.get(..SECTOR_HEADER_SIZE).unwrap_or(&[]);
        if is_erased(hdr) {
            return Err(FlashFsError::Erased);
        }
        if read_u32_at(hdr, 0) != SECTOR_MAGIC {
            return Err(FlashFsError::InvalidMagic);
        }
        let expected_crc = crc32(hdr.get(..12).unwrap_or(&[]));
        if read_u32_at(hdr, 12) != expected_crc {
            return Err(FlashFsError::CorruptCrc);
        }
        Ok(Self {
            erase_gen: read_u32_at(hdr, 4),
            sector_seq: read_u32_at(hdr, 8),
        })
    }

    /// Programs this sector header into page 0 of `sector_index`.
    pub fn write_to_flash<F: FlashDevice>(
        &self,
        flash: &mut F,
        sector_index: usize,
    ) -> Result<(), FlashFsError> {
        let base = sector_base_offset(sector_index, flash.total_size())?;
        let mut page = [FLASH_ERASED_BYTE; PAGE_SIZE];
        self.encode_page(&mut page);
        flash.program_page(base, &page)?;
        Ok(())
    }

    /// Reads and validates page 0's sector header from `sector_index`.
    pub fn read_from_flash<F: FlashDevice>(
        flash: &F,
        sector_index: usize,
    ) -> Result<Self, FlashFsError> {
        let base = sector_base_offset(sector_index, flash.total_size())?;
        let mut buf = [0u8; SECTOR_HEADER_SIZE];
        flash.read(base, &mut buf)?;
        Self::decode(&buf)
    }
}

/// Log record operation type stored in page-aligned flash entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RecordKind {
    Write = 1,
    Delete = 2,
    Mkdir = 3,
}

impl RecordKind {
    /// Returns the wire tag byte for this operation kind.
    pub fn to_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire tag byte into [`RecordKind`].
    pub fn from_u8(raw: u8) -> Result<Self, FlashFsError> {
        match raw {
            1 => Ok(Self::Write),
            2 => Ok(Self::Delete),
            3 => Ok(Self::Mkdir),
            _ => Err(FlashFsError::InvalidKind),
        }
    }
}

/// Parsed 15-byte fixed prefix of a page-aligned log record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    pub seq: u32,
    pub kind: RecordKind,
    pub path_len: u16,
    pub data_len: u32,
}

impl RecordHeader {
    /// Decodes and validates a 15-byte record header before reading the remainder of the record.
    pub fn decode_header(bytes: &[u8]) -> Result<Self, FlashFsError> {
        if bytes.len() < RECORD_HEADER_SIZE {
            return Err(FlashFsError::BufferTooSmall);
        }
        let hdr = bytes.get(..RECORD_HEADER_SIZE).unwrap_or(&[]);
        if is_erased(hdr) {
            return Err(FlashFsError::Erased);
        }
        if read_u32_at(hdr, 0) != RECORD_MAGIC {
            return Err(FlashFsError::InvalidMagic);
        }
        let seq = read_u32_at(hdr, 4);
        if seq == 0 {
            return Err(FlashFsError::InvalidLength);
        }
        let kind = RecordKind::from_u8(hdr.get(8).copied().unwrap_or(0))?;
        let path_len = read_u16_at(hdr, 9);
        let data_len = read_u32_at(hdr, 11);
        let data_len_usize = data_len as usize;
        let _ = padded_record_len(kind, usize::from(path_len), data_len_usize)?;
        Ok(Self {
            seq,
            kind,
            path_len,
            data_len,
        })
    }

    /// Returns the page-aligned on-flash byte size of this record.
    pub fn padded_len(&self) -> usize {
        let total = RECORD_OVERHEAD + usize::from(self.path_len) + self.data_len as usize;
        total.div_ceil(PAGE_SIZE) * PAGE_SIZE
    }
}

/// Borrowed view of a CRC-verified log record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedRecord<'a> {
    pub seq: u32,
    pub kind: RecordKind,
    pub path: &'a str,
    pub data: &'a [u8],
    pub padded_len: usize,
}

/// Computes the validated page-aligned byte span of a log record, or rejects oversize/invalid payloads.
pub fn padded_record_len(
    kind: RecordKind,
    path_len: usize,
    data_len: usize,
) -> Result<usize, FlashFsError> {
    if path_len == 0 || path_len > MAX_PATH_LEN {
        return Err(FlashFsError::InvalidPath);
    }
    if kind != RecordKind::Write && data_len != 0 {
        return Err(FlashFsError::InvalidLength);
    }
    if data_len > MAX_SECTOR_RECORD_BYTES {
        return Err(FlashFsError::InvalidLength);
    }
    let raw_total = RECORD_OVERHEAD + path_len + data_len;
    let padded = raw_total.div_ceil(PAGE_SIZE) * PAGE_SIZE;
    if padded > MAX_SECTOR_RECORD_BYTES {
        return Err(FlashFsError::InvalidLength);
    }
    Ok(padded)
}

/// Seals a page-aligned log record in place inside `buf`, assuming payload bytes (if any) are
/// already populated at `RECORD_HEADER_SIZE + path.len() .. RECORD_HEADER_SIZE + path.len() + data_len`.
pub fn seal_record_in_place(
    buf: &mut [u8],
    seq: u32,
    kind: RecordKind,
    path: &str,
    data_len: usize,
) -> Result<usize, FlashFsError> {
    if seq == 0 {
        return Err(FlashFsError::InvalidLength);
    }
    validate_rel_path(path)?;
    let padded = padded_record_len(kind, path.len(), data_len)?;
    if buf.len() < padded {
        return Err(FlashFsError::BufferTooSmall);
    }
    let crc_offset = RECORD_HEADER_SIZE + path.len() + data_len;
    let slice = buf.get_mut(..padded).unwrap_or(&mut []);
    slice
        .get_mut(crc_offset..padded)
        .unwrap_or(&mut [])
        .fill(FLASH_ERASED_BYTE);
    write_u32_at(slice, 0, RECORD_MAGIC);
    write_u32_at(slice, 4, seq);
    write_byte_at(slice, 8, kind.to_u8());
    let path_len_u16 = u16::try_from(path.len()).unwrap_or(0);
    let data_len_u32 = u32::try_from(data_len).unwrap_or(0);
    write_u16_at(slice, 9, path_len_u16);
    write_u32_at(slice, 11, data_len_u32);
    write_bytes_at(slice, RECORD_HEADER_SIZE, path.as_bytes());
    let sum = crc32(slice.get(..crc_offset).unwrap_or(&[]));
    write_u32_at(slice, crc_offset, sum);
    Ok(padded)
}

/// Encodes and CRC32-seals a page-aligned log record into `out`, returning the bytes written.
pub fn encode_record(
    seq: u32,
    kind: RecordKind,
    path: &str,
    data: &[u8],
    out: &mut [u8],
) -> Result<usize, FlashFsError> {
    let payload_off = RECORD_HEADER_SIZE.saturating_add(path.len());
    let needed = payload_off.saturating_add(data.len());
    if needed <= out.len() {
        write_bytes_at(out, payload_off, data);
    }
    seal_record_in_place(out, seq, kind, path, data.len())
}

/// Decodes and CRC32-verifies a page-aligned log record from `buf`.
pub fn decode_record<'a>(buf: &'a [u8]) -> Result<DecodedRecord<'a>, FlashFsError> {
    let hdr = RecordHeader::decode_header(buf)?;
    let padded_len = hdr.padded_len();
    if buf.len() < padded_len {
        return Err(FlashFsError::BufferTooSmall);
    }
    let path_start = RECORD_HEADER_SIZE;
    let data_start = path_start + usize::from(hdr.path_len);
    let crc_offset = data_start + hdr.data_len as usize;
    let stored_crc = read_u32_at(buf, crc_offset);
    let actual_crc = crc32(buf.get(..crc_offset).unwrap_or(&[]));
    if stored_crc != actual_crc {
        return Err(FlashFsError::CorruptCrc);
    }
    let path_bytes = buf.get(path_start..data_start).unwrap_or(&[]);
    let Ok(path) = core::str::from_utf8(path_bytes) else {
        return Err(FlashFsError::InvalidPath);
    };
    validate_rel_path(path)?;
    let data = buf.get(data_start..crc_offset).unwrap_or(&[]);
    Ok(DecodedRecord {
        seq: hdr.seq,
        kind: hdr.kind,
        path,
        data,
        padded_len,
    })
}

/// Re-seals a decoded flash record in place inside `buf` with an updated sequence number.
pub fn resequence_record(buf: &mut [u8], new_seq: u32) -> Result<usize, FlashFsError> {
    if new_seq == 0 {
        return Err(FlashFsError::InvalidLength);
    }
    let dec = decode_record(buf)?;
    let crc_offset = RECORD_HEADER_SIZE + dec.path.len() + dec.data.len();
    let padded_len = dec.padded_len;
    write_u32_at(buf, 4, new_seq);
    let sum = crc32(buf.get(..crc_offset).unwrap_or(&[]));
    write_u32_at(buf, crc_offset, sum);
    Ok(padded_len)
}

/// Writes an already encoded, page-aligned log record slice page-by-page into `sector_index`.
pub fn write_record_pages<F: FlashDevice>(
    flash: &mut F,
    sector_index: usize,
    offset_in_sector: usize,
    encoded: &[u8],
) -> Result<(), FlashFsError> {
    if encoded.is_empty() || !encoded.len().is_multiple_of(PAGE_SIZE) {
        return Err(FlashFsError::InvalidLength);
    }
    if encoded.len() > MAX_SECTOR_RECORD_BYTES {
        return Err(FlashFsError::InvalidLength);
    }
    if offset_in_sector < SECTOR_DATA_OFFSET || !offset_in_sector.is_multiple_of(PAGE_SIZE) {
        return Err(FlashFsError::Hal(HalError::Unaligned));
    }
    if offset_in_sector + encoded.len() > SECTOR_SIZE {
        return Err(FlashFsError::InvalidLength);
    }
    let base = sector_base_offset(sector_index, flash.total_size())?;
    let (pages, _) = encoded.as_chunks::<PAGE_SIZE>();
    for (page_idx, page) in pages.iter().enumerate() {
        let addr = base + offset_in_sector + page_idx * PAGE_SIZE;
        flash.program_page(addr, page)?;
    }
    Ok(())
}

/// Reads and validates the 15-byte header of a record at `offset_in_sector` in `sector_index`.
pub fn read_record_header_from_flash<F: FlashDevice>(
    flash: &F,
    sector_index: usize,
    offset_in_sector: usize,
) -> Result<RecordHeader, FlashFsError> {
    if offset_in_sector < SECTOR_DATA_OFFSET || !offset_in_sector.is_multiple_of(PAGE_SIZE) {
        return Err(FlashFsError::Hal(HalError::Unaligned));
    }
    if offset_in_sector + PAGE_SIZE > SECTOR_SIZE {
        return Err(FlashFsError::InvalidLength);
    }
    let base = sector_base_offset(sector_index, flash.total_size())?;
    let mut hdr = [0u8; RECORD_HEADER_SIZE];
    flash.read(base + offset_in_sector, &mut hdr)?;
    RecordHeader::decode_header(&hdr)
}

fn sector_base_offset(sector_index: usize, total_size: usize) -> Result<usize, FlashFsError> {
    let num_sectors = total_size / SECTOR_SIZE;
    if sector_index >= num_sectors {
        return Err(FlashFsError::Hal(HalError::OutOfBounds));
    }
    Ok(sector_index * SECTOR_SIZE)
}

fn read_u16_at(bytes: &[u8], offset: usize) -> u16 {
    let mut arr = [0u8; 2];
    for (d, &s) in arr.iter_mut().zip(bytes.iter().skip(offset)) {
        *d = s;
    }
    u16::from_le_bytes(arr)
}

fn read_u32_at(bytes: &[u8], offset: usize) -> u32 {
    let mut arr = [0u8; 4];
    for (d, &s) in arr.iter_mut().zip(bytes.iter().skip(offset)) {
        *d = s;
    }
    u32::from_le_bytes(arr)
}

fn write_byte_at(dst: &mut [u8], offset: usize, val: u8) {
    for d in dst.iter_mut().skip(offset).take(1) {
        *d = val;
    }
}

fn write_u16_at(dst: &mut [u8], offset: usize, val: u16) {
    write_bytes_at(dst, offset, &val.to_le_bytes());
}

fn write_u32_at(dst: &mut [u8], offset: usize, val: u32) {
    write_bytes_at(dst, offset, &val.to_le_bytes());
}

fn write_bytes_at(dst: &mut [u8], offset: usize, src: &[u8]) {
    for (d, &s) in dst.iter_mut().skip(offset).zip(src.iter()) {
        *d = s;
    }
}
