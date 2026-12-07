#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod codec;
pub mod crc32;

pub use codec::{
    align_up_page, decode_record, encode_record, is_erased, padded_record_len,
    read_record_header_from_flash, validate_rel_path, write_record_pages, DecodedRecord,
    FlashFsError, RecordHeader, RecordKind, SectorHeader, MAX_PATH_LEN, MAX_SECTOR_RECORD_BYTES,
    PAGES_PER_SECTOR, PAGE_SIZE, RECORD_CRC_SIZE, RECORD_HEADER_SIZE, RECORD_MAGIC,
    RECORD_OVERHEAD, SECTOR_DATA_OFFSET, SECTOR_HEADER_SIZE, SECTOR_MAGIC, SECTOR_SIZE,
};
pub use crc32::{crc32, crc32_finalize, crc32_init, crc32_update};

/// Returns true when `offset` aligns cleanly to a non-zero flash page size.
pub fn is_page_aligned(offset: usize, page_size: usize) -> bool {
    page_size > 0 && offset.is_multiple_of(page_size)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use std::vec;
    use std::vec::Vec;

    use pico_hal_traits::{
        validate_flash_erase, validate_flash_program, validate_flash_read, FlashDevice, HalError,
        FLASH_ERASED_BYTE,
    };

    use super::*;

    struct MemFlash {
        data: Vec<u8>,
        fail_read: bool,
        fail_program: bool,
    }

    impl MemFlash {
        fn new(sectors: usize) -> Self {
            Self {
                data: vec![FLASH_ERASED_BYTE; sectors * SECTOR_SIZE],
                fail_read: false,
                fail_program: false,
            }
        }
    }

    impl FlashDevice for MemFlash {
        fn total_size(&self) -> usize {
            self.data.len()
        }

        fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError> {
            if self.fail_read {
                return Err(HalError::IoError);
            }
            validate_flash_read(offset, buf.len(), self.data.len())?;
            buf.copy_from_slice(&self.data[offset..offset + buf.len()]);
            Ok(())
        }

        fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError> {
            if self.fail_program {
                return Err(HalError::IoError);
            }
            validate_flash_program(offset, data.len(), self.data.len())?;
            for (d, &s) in self.data[offset..offset + data.len()]
                .iter_mut()
                .zip(data.iter())
            {
                *d &= s;
            }
            Ok(())
        }

        fn erase_sector(&mut self, offset: usize) -> Result<(), HalError> {
            validate_flash_erase(offset, self.data.len())?;
            self.data[offset..offset + SECTOR_SIZE].fill(FLASH_ERASED_BYTE);
            Ok(())
        }
    }

    #[test]
    fn page_alignment_covers_all_branches() {
        assert!(is_page_aligned(512, 256));
        assert!(!is_page_aligned(300, 256));
        assert!(!is_page_aligned(0, 0));

        assert_eq!(align_up_page(0), Some(0));
        assert_eq!(align_up_page(256), Some(256));
        assert_eq!(align_up_page(1), Some(256));
        assert_eq!(align_up_page(usize::MAX), None);
    }

    #[test]
    fn crc32_matches_ieee_standard_and_streaming() {
        assert_eq!(crc32(b""), 0x0000_0000);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);

        let mut acc = crc32_init();
        acc = crc32_update(acc, b"1234");
        acc = crc32_update(acc, b"56789");
        assert_eq!(crc32_finalize(acc), 0xCBF4_3926);
    }

    #[test]
    fn error_labels_and_path_validation_cover_all_branches() {
        let errs = [
            FlashFsError::from(HalError::Unaligned),
            FlashFsError::Erased,
            FlashFsError::InvalidMagic,
            FlashFsError::CorruptCrc,
            FlashFsError::InvalidKind,
            FlashFsError::InvalidPath,
            FlashFsError::InvalidLength,
            FlashFsError::BufferTooSmall,
        ];
        for e in errs {
            assert!(!e.as_str().is_empty());
        }

        assert!(validate_rel_path("www/index.html").is_ok());
        assert_eq!(validate_rel_path(""), Err(FlashFsError::InvalidPath));
        let long_path = "a".repeat(MAX_PATH_LEN + 1);
        assert_eq!(
            validate_rel_path(&long_path),
            Err(FlashFsError::InvalidPath)
        );
        assert_eq!(validate_rel_path("a\0b"), Err(FlashFsError::InvalidPath));
        assert_eq!(validate_rel_path("/etc/a"), Err(FlashFsError::InvalidPath));
        assert_eq!(validate_rel_path("dir/"), Err(FlashFsError::InvalidPath));
        assert_eq!(validate_rel_path("a//b"), Err(FlashFsError::InvalidPath));
        assert_eq!(validate_rel_path("./a"), Err(FlashFsError::InvalidPath));
        assert_eq!(validate_rel_path("a/../b"), Err(FlashFsError::InvalidPath));
    }

    #[test]
    fn sector_header_round_trip_and_single_bit_flip_corruption() {
        let hdr = SectorHeader {
            erase_gen: 7,
            sector_seq: 42,
        };
        let mut page = [0u8; PAGE_SIZE];
        hdr.encode_page(&mut page);
        assert_eq!(SectorHeader::decode(&page), Ok(hdr));
        assert!(is_erased(&page[SECTOR_HEADER_SIZE..]));

        assert_eq!(
            SectorHeader::decode(&[0u8; SECTOR_HEADER_SIZE - 1]),
            Err(FlashFsError::BufferTooSmall)
        );
        assert_eq!(
            SectorHeader::decode(&[FLASH_ERASED_BYTE; SECTOR_HEADER_SIZE]),
            Err(FlashFsError::Erased)
        );

        // Single-bit flip in every byte of the 16-byte sector header must fail cleanly.
        for byte_idx in 0..SECTOR_HEADER_SIZE {
            for bit in 0..8 {
                let mut corrupted = page;
                corrupted[byte_idx] ^= 1u8 << bit;
                let res = SectorHeader::decode(&corrupted);
                assert!(
                    matches!(
                        res,
                        Err(FlashFsError::InvalidMagic | FlashFsError::CorruptCrc)
                    ),
                    "byte={byte_idx} bit={bit} produced {res:?}"
                );
            }
        }

        let mut flash = MemFlash::new(2);
        hdr.write_to_flash(&mut flash, 0).unwrap();
        assert_eq!(SectorHeader::read_from_flash(&flash, 0), Ok(hdr));
        assert_eq!(
            SectorHeader::read_from_flash(&flash, 1),
            Err(FlashFsError::Erased)
        );
        assert_eq!(
            hdr.write_to_flash(&mut flash, 2),
            Err(FlashFsError::Hal(HalError::OutOfBounds))
        );
        assert_eq!(
            SectorHeader::read_from_flash(&flash, 2),
            Err(FlashFsError::Hal(HalError::OutOfBounds))
        );

        flash.fail_program = true;
        assert_eq!(
            hdr.write_to_flash(&mut flash, 1),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        flash.fail_program = false;
        flash.fail_read = true;
        assert_eq!(
            SectorHeader::read_from_flash(&flash, 0),
            Err(FlashFsError::Hal(HalError::IoError))
        );
    }

    #[test]
    fn record_round_trip_single_bit_flip_and_flash_page_io() {
        let mut buf = [0u8; MAX_SECTOR_RECORD_BYTES];

        // Write record round-trip
        let payload = b"hello picoOS persistent config\n";
        let len =
            encode_record(11, RecordKind::Write, "www/index.html", payload, &mut buf).unwrap();
        assert_eq!(len, PAGE_SIZE);
        let decoded = decode_record(&buf[..len]).unwrap();
        assert_eq!(decoded.seq, 11);
        assert_eq!(decoded.kind, RecordKind::Write);
        assert_eq!(decoded.path, "www/index.html");
        assert_eq!(decoded.data, payload);
        assert_eq!(decoded.padded_len, PAGE_SIZE);

        // Single-bit flip in EVERY active byte of header + path + payload + CRC must fail cleanly.
        let active_len = RECORD_OVERHEAD + "www/index.html".len() + payload.len();
        for byte_idx in 0..active_len {
            let mut corrupted = [0u8; PAGE_SIZE];
            corrupted.copy_from_slice(&buf[..PAGE_SIZE]);
            corrupted[byte_idx] ^= 0x01;
            let res = decode_record(&corrupted);
            assert!(res.is_err(), "byte {byte_idx} accepted corruption");
        }

        // Delete and Mkdir round-trips
        let del_len = encode_record(12, RecordKind::Delete, "old.txt", b"", &mut buf).unwrap();
        assert_eq!(
            decode_record(&buf[..del_len]),
            Ok(DecodedRecord {
                seq: 12,
                kind: RecordKind::Delete,
                path: "old.txt",
                data: b"",
                padded_len: PAGE_SIZE,
            })
        );
        let mk_len = encode_record(13, RecordKind::Mkdir, "www", b"", &mut buf).unwrap();
        assert_eq!(
            decode_record(&buf[..mk_len]).map(|r| r.kind),
            Ok(RecordKind::Mkdir)
        );

        // Validation errors cleanly rejected without panicking
        assert_eq!(
            encode_record(0, RecordKind::Write, "a", b"x", &mut buf),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            encode_record(1, RecordKind::Write, "", b"x", &mut buf),
            Err(FlashFsError::InvalidPath)
        );
        assert_eq!(
            encode_record(1, RecordKind::Delete, "a", b"x", &mut buf),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            padded_record_len(RecordKind::Write, MAX_PATH_LEN, MAX_SECTOR_RECORD_BYTES),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            padded_record_len(
                RecordKind::Write,
                MAX_PATH_LEN,
                MAX_SECTOR_RECORD_BYTES - 10
            ),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            padded_record_len(RecordKind::Write, 0, 0),
            Err(FlashFsError::InvalidPath)
        );
        assert_eq!(
            padded_record_len(RecordKind::Write, MAX_PATH_LEN + 1, 0),
            Err(FlashFsError::InvalidPath)
        );
        let mut tiny = [0u8; 8];
        assert_eq!(
            encode_record(1, RecordKind::Write, "a", b"x", &mut tiny),
            Err(FlashFsError::BufferTooSmall)
        );

        // RecordHeader edge errors (short, erased, bad magic, seq=0, bad kind, truncated record)
        assert_eq!(
            RecordHeader::decode_header(&tiny),
            Err(FlashFsError::BufferTooSmall)
        );
        assert_eq!(
            RecordHeader::decode_header(&[FLASH_ERASED_BYTE; RECORD_HEADER_SIZE]),
            Err(FlashFsError::Erased)
        );

        // Synthesize valid-CRC records with bad UTF-8 or bad path to exercise post-CRC path guards
        let mut bad_utf8 = [FLASH_ERASED_BYTE; PAGE_SIZE];
        bad_utf8[..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        bad_utf8[4..8].copy_from_slice(&1u32.to_le_bytes());
        bad_utf8[8] = 1;
        bad_utf8[9..11].copy_from_slice(&2u16.to_le_bytes());
        bad_utf8[11..15].copy_from_slice(&0u32.to_le_bytes());
        bad_utf8[15..17].copy_from_slice(&[0xFF, 0xFE]);
        let bad_crc = crc32(&bad_utf8[..17]);
        bad_utf8[17..21].copy_from_slice(&bad_crc.to_le_bytes());
        assert_eq!(decode_record(&bad_utf8), Err(FlashFsError::InvalidPath));

        let mut bad_dot_path = bad_utf8;
        bad_dot_path[15..17].copy_from_slice(b"..");
        let dot_crc = crc32(&bad_dot_path[..17]);
        bad_dot_path[17..21].copy_from_slice(&dot_crc.to_le_bytes());
        assert_eq!(decode_record(&bad_dot_path), Err(FlashFsError::InvalidPath));

        // Buffer smaller than padded_len
        assert_eq!(
            decode_record(&bad_dot_path[..RECORD_HEADER_SIZE]),
            Err(FlashFsError::BufferTooSmall)
        );

        // Bad seq == 0 and bad kind == 9 and u32::MAX overflow in decode_header
        let mut hdr_mut = [0u8; RECORD_HEADER_SIZE];
        hdr_mut[..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        assert_eq!(
            RecordHeader::decode_header(&hdr_mut),
            Err(FlashFsError::InvalidLength)
        );
        hdr_mut[4..8].copy_from_slice(&1u32.to_le_bytes());
        hdr_mut[8] = 9;
        assert_eq!(
            RecordHeader::decode_header(&hdr_mut),
            Err(FlashFsError::InvalidKind)
        );
        hdr_mut[8] = 1;
        hdr_mut[9..11].copy_from_slice(&1u16.to_le_bytes());
        hdr_mut[11..15].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(
            RecordHeader::decode_header(&hdr_mut),
            Err(FlashFsError::InvalidLength)
        );

        // Multi-page record flash write + read_record_header_from_flash
        let large_payload = vec![b'P'; 600];
        let large_len = encode_record(
            14,
            RecordKind::Write,
            "www/big.html",
            &large_payload,
            &mut buf,
        )
        .unwrap();
        assert_eq!(large_len, PAGE_SIZE * 3);

        let mut flash = MemFlash::new(2);
        SectorHeader {
            erase_gen: 1,
            sector_seq: 1,
        }
        .write_to_flash(&mut flash, 0)
        .unwrap();
        write_record_pages(&mut flash, 0, SECTOR_DATA_OFFSET, &buf[..large_len]).unwrap();
        let read_hdr = read_record_header_from_flash(&flash, 0, SECTOR_DATA_OFFSET).unwrap();
        assert_eq!(read_hdr.seq, 14);
        assert_eq!(read_hdr.padded_len(), large_len);

        let mut page_read = vec![0u8; read_hdr.padded_len()];
        flash.read(SECTOR_DATA_OFFSET, &mut page_read).unwrap();
        let round = decode_record(&page_read).unwrap();
        assert_eq!(round.data, large_payload.as_slice());

        // Flash page write/read bounds and alignment guards
        assert_eq!(
            write_record_pages(&mut flash, 0, SECTOR_DATA_OFFSET, &[]),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            write_record_pages(&mut flash, 0, SECTOR_DATA_OFFSET, &[0u8; 10]),
            Err(FlashFsError::InvalidLength)
        );
        let too_big = vec![0u8; SECTOR_SIZE];
        assert_eq!(
            write_record_pages(&mut flash, 0, SECTOR_DATA_OFFSET, &too_big),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            write_record_pages(&mut flash, 0, 0, &buf[..PAGE_SIZE]),
            Err(FlashFsError::Hal(HalError::Unaligned))
        );
        assert_eq!(
            write_record_pages(&mut flash, 0, SECTOR_DATA_OFFSET + 1, &buf[..PAGE_SIZE]),
            Err(FlashFsError::Hal(HalError::Unaligned))
        );
        assert_eq!(
            write_record_pages(&mut flash, 0, SECTOR_SIZE - PAGE_SIZE, &buf[..large_len]),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            write_record_pages(&mut flash, 9, SECTOR_DATA_OFFSET, &buf[..PAGE_SIZE]),
            Err(FlashFsError::Hal(HalError::OutOfBounds))
        );

        assert_eq!(
            read_record_header_from_flash(&flash, 0, 0),
            Err(FlashFsError::Hal(HalError::Unaligned))
        );
        assert_eq!(
            read_record_header_from_flash(&flash, 0, SECTOR_DATA_OFFSET + 1),
            Err(FlashFsError::Hal(HalError::Unaligned))
        );
        assert_eq!(
            read_record_header_from_flash(&flash, 0, SECTOR_SIZE),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            read_record_header_from_flash(&flash, 9, SECTOR_DATA_OFFSET),
            Err(FlashFsError::Hal(HalError::OutOfBounds))
        );

        flash.fail_program = true;
        assert_eq!(
            write_record_pages(&mut flash, 1, SECTOR_DATA_OFFSET, &buf[..PAGE_SIZE]),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        flash.fail_program = false;
        flash.fail_read = true;
        assert_eq!(
            read_record_header_from_flash(&flash, 0, SECTOR_DATA_OFFSET),
            Err(FlashFsError::Hal(HalError::IoError))
        );
    }
}
