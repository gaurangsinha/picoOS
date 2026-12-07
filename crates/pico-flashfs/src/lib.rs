#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod codec;
pub mod crc32;
pub mod fs;

pub use codec::{
    align_up_page, decode_record, encode_record, is_erased, padded_record_len,
    read_record_header_from_flash, resequence_record, seal_record_in_place, validate_rel_path,
    write_record_pages, DecodedRecord, FlashFsError, RecordHeader, RecordKind, SectorHeader,
    MAX_PATH_LEN, MAX_SECTOR_RECORD_BYTES, PAGES_PER_SECTOR, PAGE_SIZE, RECORD_CRC_SIZE,
    RECORD_HEADER_SIZE, RECORD_MAGIC, RECORD_OVERHEAD, SECTOR_DATA_OFFSET, SECTOR_HEADER_SIZE,
    SECTOR_MAGIC, SECTOR_SIZE,
};
pub use crc32::{crc32, crc32_finalize, crc32_init, crc32_update};
pub use fs::{FlashFs, FlashStat, MAX_INDEX_ENTRIES, MAX_SECTORS, MIN_SECTORS};

/// Returns true when `offset` aligns cleanly to a non-zero flash page size.
pub fn is_page_aligned(offset: usize, page_size: usize) -> bool {
    page_size > 0 && offset.is_multiple_of(page_size)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use std::collections::BTreeMap;
    use std::format;
    use std::string::String;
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
        fail_read_after: Option<usize>,
        reads: core::cell::Cell<usize>,
        fail_program: bool,
        program_calls: usize,
        fail_program_at: Option<(usize, usize)>,
        fail_erase: bool,
        erase_calls: usize,
        fail_erase_at: Option<(usize, bool)>,
    }

    impl MemFlash {
        fn new(sectors: usize) -> Self {
            Self::from_bytes(vec![FLASH_ERASED_BYTE; sectors * SECTOR_SIZE])
        }

        fn from_bytes(data: Vec<u8>) -> Self {
            Self {
                data,
                fail_read: false,
                fail_read_after: None,
                reads: core::cell::Cell::new(0),
                fail_program: false,
                program_calls: 0,
                fail_program_at: None,
                fail_erase: false,
                erase_calls: 0,
                fail_erase_at: None,
            }
        }
    }

    impl FlashDevice for MemFlash {
        fn total_size(&self) -> usize {
            self.data.len()
        }

        fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError> {
            let cur = self.reads.get();
            self.reads.set(cur + 1);
            if self.fail_read {
                return Err(HalError::IoError);
            }
            if let Some(target) = self.fail_read_after {
                if cur >= target {
                    return Err(HalError::IoError);
                }
            }
            validate_flash_read(offset, buf.len(), self.data.len())?;
            buf.copy_from_slice(&self.data[offset..offset + buf.len()]);
            Ok(())
        }

        fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError> {
            let call_idx = self.program_calls;
            self.program_calls += 1;
            if self.fail_program {
                return Err(HalError::IoError);
            }
            validate_flash_program(offset, data.len(), self.data.len())?;
            if let Some((target_call, partial_bytes)) = self.fail_program_at {
                if call_idx == target_call {
                    let cut = partial_bytes.min(data.len());
                    for (d, &s) in self.data[offset..offset + cut]
                        .iter_mut()
                        .zip(data[..cut].iter())
                    {
                        *d &= s;
                    }
                    return Err(HalError::IoError);
                }
            }
            for (d, &s) in self.data[offset..offset + data.len()]
                .iter_mut()
                .zip(data.iter())
            {
                *d &= s;
            }
            Ok(())
        }

        fn erase_sector(&mut self, offset: usize) -> Result<(), HalError> {
            let call_idx = self.erase_calls;
            self.erase_calls += 1;
            if self.fail_erase {
                return Err(HalError::IoError);
            }
            validate_flash_erase(offset, self.data.len())?;
            if let Some((target_call, corrupt_header)) = self.fail_erase_at {
                if call_idx == target_call {
                    if corrupt_header {
                        self.data[offset..offset + 8].fill(0x00);
                    }
                    return Err(HalError::IoError);
                }
            }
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
            FlashFsError::NotFound,
            FlashFsError::AlreadyExists,
            FlashFsError::NotADirectory,
            FlashFsError::IsADirectory,
            FlashFsError::DirectoryNotEmpty,
            FlashFsError::NoSpace,
            FlashFsError::Unformatted,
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

        let active_len = RECORD_OVERHEAD + "www/index.html".len() + payload.len();
        for byte_idx in 0..active_len {
            let mut corrupted = [0u8; PAGE_SIZE];
            corrupted.copy_from_slice(&buf[..PAGE_SIZE]);
            corrupted[byte_idx] ^= 0x01;
            let res = decode_record(&corrupted);
            assert!(res.is_err(), "byte {byte_idx} accepted corruption");
        }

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
        let mut barely_short = [0u8; 30];
        assert_eq!(
            encode_record(1, RecordKind::Write, "a", b"x", &mut barely_short),
            Err(FlashFsError::BufferTooSmall)
        );

        assert_eq!(
            RecordHeader::decode_header(&tiny),
            Err(FlashFsError::BufferTooSmall)
        );
        assert_eq!(
            RecordHeader::decode_header(&[FLASH_ERASED_BYTE; RECORD_HEADER_SIZE]),
            Err(FlashFsError::Erased)
        );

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

        assert_eq!(
            decode_record(&bad_dot_path[..RECORD_HEADER_SIZE]),
            Err(FlashFsError::BufferTooSmall)
        );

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

    #[test]
    fn flashfs_format_hierarchy_remount_list_rw_and_delete() {
        let mut flash = MemFlash::new(4);
        assert_eq!(
            FlashFs::mount(&flash).err(),
            Some(FlashFsError::Unformatted)
        );

        let mut fs = FlashFs::mount_or_format(&mut flash).unwrap();
        assert_eq!(fs.gc_count(), 0);
        assert_eq!(fs.sector_erase_gen(0), Some(1));
        assert_eq!(fs.sector_erase_gen(99), None);
        assert_eq!(fs.sector_usage(), (1, 4));
        assert_eq!(fs.entry_count(), 0);
        assert_eq!(
            fs.stat(""),
            Ok(FlashStat {
                is_dir: true,
                size: 0
            })
        );

        // Hierarchy: /etc/www/index.html + /etc/www/sub/app.css + empty file
        fs.mkdir(&mut flash, "www").unwrap();
        assert_eq!(
            fs.mkdir(&mut flash, "www"),
            Err(FlashFsError::AlreadyExists)
        );
        fs.mkdir(&mut flash, "www/sub").unwrap();
        fs.write_at(&mut flash, "www/index.html", 0, b"<h1>hi</h1>", true, false)
            .unwrap();
        fs.write_at(&mut flash, "www/sub/app.css", 0, b"body{}", true, false)
            .unwrap();
        fs.write_at(&mut flash, "empty.txt", 0, b"", true, false)
            .unwrap();
        // Partial overwrite + append + truncate on existing file and empty file
        fs.write_at(&mut flash, "empty.txt", 0, b"a", false, false)
            .unwrap();
        fs.write_at(&mut flash, "www/index.html", 4, b"OK", false, false)
            .unwrap();
        fs.write_at(&mut flash, "www/index.html", 0, b"!", false, true)
            .unwrap();

        let mut read_buf = [0u8; 64];
        let n = fs
            .read_at(&flash, "www/index.html", 0, &mut read_buf)
            .unwrap();
        assert_eq!(&read_buf[..n], b"<h1>OK</h1>!");
        assert_eq!(
            fs.read_at(&flash, "www/index.html", 99, &mut read_buf),
            Ok(0)
        );
        assert_eq!(fs.read_at(&flash, "www/index.html", 0, &mut []), Ok(0));

        // Directory & file list checks
        let mut root_names: Vec<(String, bool)> = Vec::new();
        fs.list("", &mut |name, st| {
            root_names.push((String::from(name), st.is_dir));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            root_names,
            vec![
                (String::from("www"), true),
                (String::from("empty.txt"), false)
            ]
        );

        let mut www_names: Vec<String> = Vec::new();
        fs.list("www", &mut |name, _| {
            www_names.push(String::from(name));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            www_names,
            vec![String::from("sub"), String::from("index.html")]
        );

        // Visitor error propagation
        assert_eq!(
            fs.list("", &mut |_, _| Err(FlashFsError::BufferTooSmall)),
            Err(FlashFsError::BufferTooSmall)
        );
        assert_eq!(
            fs.list("missing", &mut |_, _| Ok(())),
            Err(FlashFsError::NotFound)
        );
        assert_eq!(
            fs.list("www/index.html", &mut |_, _| Ok(())),
            Err(FlashFsError::NotADirectory)
        );

        // Remove non-empty directory fails until children removed
        assert_eq!(
            fs.remove(&mut flash, "www"),
            Err(FlashFsError::DirectoryNotEmpty)
        );
        assert_eq!(fs.remove(&mut flash, "nope"), Err(FlashFsError::NotFound));
        fs.remove(&mut flash, "empty.txt").unwrap();

        // Remount fresh FlashFs over same flash and verify full persistence
        let mut fs2 = FlashFs::mount_or_format(&mut flash).unwrap();
        assert_eq!(fs2.entry_count(), 4);
        assert_eq!(fs2.stat("empty.txt"), Err(FlashFsError::NotFound));
        let n2 = fs2
            .read_at(&flash, "www/index.html", 0, &mut read_buf)
            .unwrap();
        assert_eq!(&read_buf[..n2], b"<h1>OK</h1>!");
        assert!(fs2.usage_bytes().0 > 0);

        // Delete remaining files/dirs cleanly and factory reset via erase_all
        fs2.remove(&mut flash, "www/sub/app.css").unwrap();
        fs2.remove(&mut flash, "www/sub").unwrap();
        fs2.remove(&mut flash, "www/index.html").unwrap();
        fs2.remove(&mut flash, "www").unwrap();
        assert_eq!(fs2.entry_count(), 0);
        fs2.erase_all(&mut flash).unwrap();
        assert_eq!(fs2.entry_count(), 0);

        // Error checks on operations
        fs2.mkdir(&mut flash, "d").unwrap();
        fs2.write_at(&mut flash, "f", 0, b"x", true, false).unwrap();
        assert_eq!(
            fs2.write_at(&mut flash, "d", 0, b"x", true, false),
            Err(FlashFsError::IsADirectory)
        );
        assert_eq!(
            fs2.read_at(&flash, "d", 0, &mut read_buf),
            Err(FlashFsError::IsADirectory)
        );
        assert_eq!(
            fs2.read_at(&flash, "no", 0, &mut read_buf),
            Err(FlashFsError::NotFound)
        );
        assert_eq!(
            fs2.write_at(&mut flash, "no/x", 0, b"x", true, false),
            Err(FlashFsError::NotFound)
        );
        assert_eq!(
            fs2.write_at(&mut flash, "f/x", 0, b"x", true, false),
            Err(FlashFsError::NotADirectory)
        );
        assert_eq!(
            fs2.write_at(
                &mut flash,
                "f",
                MAX_SECTOR_RECORD_BYTES + 1,
                b"x",
                false,
                false
            ),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            fs2.write_at(
                &mut flash,
                "f",
                0,
                &[0u8; MAX_SECTOR_RECORD_BYTES + 1],
                false,
                false
            ),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(
            fs2.write_at(&mut flash, "f", 2000, &[0u8; 2000], false, false),
            Err(FlashFsError::InvalidLength)
        );
        assert_eq!(fs2.stat(".."), Err(FlashFsError::InvalidPath));
        assert_eq!(
            fs2.list("..", &mut |_, _| Ok(())),
            Err(FlashFsError::InvalidPath)
        );
        assert_eq!(
            fs2.read_at(&flash, "..", 0, &mut read_buf),
            Err(FlashFsError::InvalidPath)
        );
        assert_eq!(
            fs2.write_at(&mut flash, "..", 0, b"x", true, false),
            Err(FlashFsError::InvalidPath)
        );
        assert_eq!(fs2.mkdir(&mut flash, ".."), Err(FlashFsError::InvalidPath));
        assert_eq!(fs2.mkdir(&mut flash, "no/sub"), Err(FlashFsError::NotFound));
        assert_eq!(fs2.remove(&mut flash, ".."), Err(FlashFsError::InvalidPath));
    }

    #[test]
    fn flashfs_torn_tails_sector_rollover_sorting_and_capacity_limits() {
        // Test sector sequence sorting across sectors, torn headers, torn records, full sector,
        // sparse reserve limit (<2 erased sectors), and MAX_INDEX_ENTRIES saturation.
        let mut flash = MemFlash::new(4);
        let mut fs = FlashFs::format(&mut flash).unwrap();

        // Fill sector 0 (3840 bytes usable) using 15 x 256B writes of same file so it spills into sector 1
        for i in 0..16u8 {
            fs.write_at(&mut flash, "k", 0, &[i], true, false).unwrap();
        }
        assert_eq!(fs.sector_usage().0, 2);

        // Saturate all 3 usable sectors with distinct live files until flash is genuinely full -> NoSpace
        let big = vec![b'B'; 3700];
        let mut live_idx = 0u32;
        let err = loop {
            let key = format!("k{live_idx}");
            live_idx += 1;
            match fs.write_at(&mut flash, &key, 0, &big, true, false) {
                Ok(_) => {}
                Err(e) => break e,
            }
        };
        assert_eq!(err, FlashFsError::NoSpace);

        // Corrupt sector header on sector 3 (unused spare -> InvalidMagic on mount)
        flash.data[3 * SECTOR_SIZE] = 0x00;
        // Write a full 256B-sealed file at sector 1 and a torn tail record at free slot in current head
        let mut flash_torn = MemFlash::new(3);
        // Put sector_seq = 2 on sector 0, sector_seq = 1 on sector 1 (reverse order -> exercises sort!)
        SectorHeader {
            erase_gen: 1,
            sector_seq: 2,
        }
        .write_to_flash(&mut flash_torn, 0)
        .unwrap();
        SectorHeader {
            erase_gen: 1,
            sector_seq: 1,
        }
        .write_to_flash(&mut flash_torn, 1)
        .unwrap();
        // Sector 2 has corrupted CRC header (marked Invalid cleanly)
        let mut bad_hdr = [0u8; PAGE_SIZE];
        SectorHeader {
            erase_gen: 1,
            sector_seq: 99,
        }
        .encode_page(&mut bad_hdr);
        bad_hdr[12] ^= 0xFF;
        flash_torn.program_page(2 * SECTOR_SIZE, &bad_hdr).unwrap();

        // Sector 1 has valid Delete("ghost") (missing entry tombstone) + valid Write("a", "v1") + torn CRC record
        let mut rbuf = [0u8; MAX_SECTOR_RECORD_BYTES];
        let l1 = encode_record(1, RecordKind::Delete, "ghost", b"", &mut rbuf).unwrap();
        write_record_pages(&mut flash_torn, 1, SECTOR_DATA_OFFSET, &rbuf[..l1]).unwrap();
        let l2 = encode_record(2, RecordKind::Write, "a", b"v1", &mut rbuf).unwrap();
        write_record_pages(&mut flash_torn, 1, SECTOR_DATA_OFFSET + l1, &rbuf[..l2]).unwrap();
        // Append torn header at next page of sector 1 (Corrupt magic -> broken)
        let mut garbage = [FLASH_ERASED_BYTE; PAGE_SIZE];
        garbage[0..4].copy_from_slice(b"BAD!");
        flash_torn
            .program_page(SECTOR_SIZE + SECTOR_DATA_OFFSET + l1 + l2, &garbage)
            .unwrap();

        // Sector 0 has valid Write("b", "v2") followed by torn-CRC valid header at end of sector 0
        let l3 = encode_record(3, RecordKind::Write, "b", b"v2", &mut rbuf).unwrap();
        write_record_pages(&mut flash_torn, 0, SECTOR_DATA_OFFSET, &rbuf[..l3]).unwrap();
        // Fill middle of sector 0 with an entry right before last page, then at last page write valid header claiming 512B (overflows sector!)
        let l4 = encode_record(4, RecordKind::Write, "c", b"ok", &mut rbuf).unwrap();
        write_record_pages(&mut flash_torn, 0, SECTOR_SIZE - PAGE_SIZE * 2, &rbuf[..l4]).unwrap();
        // At SECTOR_DATA_OFFSET + l3, write valid-looking record whose CRC byte is corrupted
        let l_bad = encode_record(5, RecordKind::Write, "bad", b"xyz", &mut rbuf).unwrap();
        rbuf[RECORD_HEADER_SIZE + 3] ^= 0xFF;
        write_record_pages(&mut flash_torn, 0, SECTOR_DATA_OFFSET + l3, &rbuf[..l_bad]).unwrap();

        let remounted = FlashFs::mount(&flash_torn).unwrap();
        assert_eq!(
            remounted.stat("a"),
            Ok(FlashStat {
                is_dir: false,
                size: 2
            })
        );
        assert_eq!(
            remounted.stat("b"),
            Ok(FlashStat {
                is_dir: false,
                size: 2
            })
        );
        assert_eq!(remounted.stat("bad"), Err(FlashFsError::NotFound));

        // Also test oversize record header right at last page of sector (off + padded > SECTOR_SIZE) + exact full sector termination
        let mut flash_end = MemFlash::new(2);
        SectorHeader {
            erase_gen: 1,
            sector_seq: 1,
        }
        .write_to_flash(&mut flash_end, 0)
        .unwrap();
        // Record claiming 512B starting at SECTOR_SIZE - 256
        let large_hdr_len =
            encode_record(1, RecordKind::Write, "big", &[b'X'; 300], &mut rbuf).unwrap();
        assert_eq!(large_hdr_len, PAGE_SIZE * 2);
        flash_end
            .program_page(SECTOR_SIZE - PAGE_SIZE, &rbuf[..PAGE_SIZE])
            .unwrap();
        let mut fill_page = [FLASH_ERASED_BYTE; PAGE_SIZE];
        let mut off = SECTOR_DATA_OFFSET;
        while off < SECTOR_SIZE - PAGE_SIZE {
            let plen = encode_record(
                (off as u32) / 256 + 10,
                RecordKind::Write,
                "f",
                b"z",
                &mut fill_page,
            )
            .unwrap();
            flash_end.program_page(off, &fill_page[..plen]).unwrap();
            off += plen;
        }
        let fs_end = FlashFs::mount(&flash_end).unwrap();
        // With 0 erased sectors left when head is sealed full, write returns NoSpace via `best_erased == None`!
        SectorHeader {
            erase_gen: 1,
            sector_seq: 2,
        }
        .write_to_flash(&mut flash_end, 1)
        .unwrap();
        // Also fill sector 1 completely so `while off < SECTOR_SIZE` naturally exits at SECTOR_SIZE!
        let mut off2 = SECTOR_DATA_OFFSET;
        while off2 < SECTOR_SIZE {
            let plen = encode_record(
                100 + (off2 as u32) / 256,
                RecordKind::Write,
                "f",
                b"z",
                &mut fill_page,
            )
            .unwrap();
            flash_end
                .program_page(SECTOR_SIZE + off2, &fill_page[..plen])
                .unwrap();
            off2 += plen;
        }
        let mut fs_full = FlashFs::mount(&flash_end).unwrap();
        // Sector 1 treated as Invalid when all sectors appear Active (aborted GC invariant),
        // reclaimed on next write so overwriting "f" succeeds cleanly.
        fs_full
            .write_at(&mut flash_end, "f", 0, b"new", true, false)
            .unwrap();

        // With 100% live 2-sector flash, write_at, mkdir, and remove all cleanly return NoSpace
        let mut f_packed = MemFlash::new(2);
        let mut fs_packed = FlashFs::format(&mut f_packed).unwrap();
        fs_packed
            .write_at(&mut f_packed, "full", 0, &[b'P'; 3600], true, false)
            .unwrap();
        assert_eq!(
            fs_packed.write_at(&mut f_packed, "full2", 0, b"x", true, false),
            Err(FlashFsError::NoSpace)
        );
        assert_eq!(
            fs_packed.mkdir(&mut f_packed, "new_dir"),
            Err(FlashFsError::NoSpace)
        );
        assert_eq!(
            fs_packed.remove(&mut f_packed, "full"),
            Err(FlashFsError::NoSpace)
        );
        let _ = fs_end.entry_count();

        // Bounded index overflow: 64 active entries OK, 65th fails both in write_at/mkdir and mount!
        let mut flash_idx = MemFlash::new(7);
        let mut fs_idx = FlashFs::format(&mut flash_idx).unwrap();
        for i in 0..MAX_INDEX_ENTRIES {
            let name = format!("f{i}");
            fs_idx
                .write_at(&mut flash_idx, &name, 0, b"x", true, false)
                .unwrap();
        }
        assert_eq!(
            fs_idx.write_at(&mut flash_idx, "extra", 0, b"x", true, false),
            Err(FlashFsError::NoSpace)
        );
        assert_eq!(
            fs_idx.mkdir(&mut flash_idx, "extra_dir"),
            Err(FlashFsError::NoSpace)
        );

        // Append a 65th unique record straight to flash_idx and confirm mount rejects >64 live entries cleanly
        let l_extra = encode_record(999, RecordKind::Write, "extra", b"x", &mut rbuf).unwrap();
        // Put in sector 5 directly
        SectorHeader {
            erase_gen: 1,
            sector_seq: 99,
        }
        .write_to_flash(&mut flash_idx, 5)
        .unwrap();
        write_record_pages(&mut flash_idx, 5, SECTOR_DATA_OFFSET, &rbuf[..l_extra]).unwrap();
        assert_eq!(
            FlashFs::mount(&flash_idx).err(),
            Some(FlashFsError::NoSpace)
        );

        // Geometry & HAL I/O error branches during format/mount/read_at/write_at/mkdir/remove
        let bad_geom_odd = MemFlash::from_bytes(vec![0xFF; 5000]);
        assert_eq!(
            FlashFs::mount(&bad_geom_odd).err(),
            Some(FlashFsError::InvalidLength)
        );
        let mut tiny_flash = MemFlash::new(1);
        assert_eq!(
            FlashFs::mount(&tiny_flash).err(),
            Some(FlashFsError::InvalidLength)
        );
        assert_eq!(
            FlashFs::format(&mut tiny_flash).err(),
            Some(FlashFsError::InvalidLength)
        );

        let mut err_flash = MemFlash::new(2);
        err_flash.fail_erase = true;
        assert_eq!(
            FlashFs::format(&mut err_flash).err(),
            Some(FlashFsError::Hal(HalError::IoError))
        );
        err_flash.fail_erase = false;
        err_flash.fail_program = true;
        assert_eq!(
            FlashFs::format(&mut err_flash).err(),
            Some(FlashFsError::Hal(HalError::IoError))
        );
        err_flash.fail_program = false;
        err_flash.fail_read = true;
        assert_eq!(
            FlashFs::mount_or_format(&mut err_flash).err(),
            Some(FlashFsError::Hal(HalError::IoError))
        );

        // Valid formatted flash where reads fail at header vs record header vs record body
        let mut base = MemFlash::new(2);
        let mut fs_b = FlashFs::format(&mut base).unwrap();
        fs_b.write_at(&mut base, "a", 0, b"123", true, false)
            .unwrap();

        let mut cr1 = MemFlash::from_bytes(base.data.clone());
        cr1.fail_read_after = Some(2); // fails on read_record_header_from_flash
        assert_eq!(
            FlashFs::mount(&cr1).err(),
            Some(FlashFsError::Hal(HalError::IoError))
        );

        let mut cr2 = MemFlash::from_bytes(base.data.clone());
        cr2.fail_read_after = Some(3); // fails on flash.read of full record body
        assert_eq!(
            FlashFs::mount(&cr2).err(),
            Some(FlashFsError::Hal(HalError::IoError))
        );

        // Read/program errors during runtime fs ops
        base.fail_read = true;
        assert_eq!(
            fs_b.read_at(&base, "a", 0, &mut [0u8; 4]),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        assert_eq!(
            fs_b.write_at(&mut base, "a", 1, b"z", false, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        base.fail_read = false;
        base.fail_program = true;
        assert_eq!(
            fs_b.write_at(&mut base, "a", 0, b"z", true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        assert_eq!(
            fs_b.mkdir(&mut base, "sub"),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        assert_eq!(
            fs_b.remove(&mut base, "a"),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        base.fail_program = false;
        base.fail_erase = true;
        assert_eq!(
            fs_b.erase_all(&mut base),
            Err(FlashFsError::Hal(HalError::IoError))
        );

        // Also cover sector rollover write_to_flash failure when > 1 sector needed
        let mut roll_flash = MemFlash::new(4);
        let mut fs_roll = FlashFs::format(&mut roll_flash).unwrap();
        let chunk = vec![b'Q'; 1800];
        fs_roll
            .write_at(&mut roll_flash, "x", 0, &chunk, true, false)
            .unwrap();
        fs_roll
            .write_at(&mut roll_flash, "x", 0, &chunk, true, false)
            .unwrap();
        roll_flash.fail_program = true;
        assert_eq!(
            fs_roll.write_at(&mut roll_flash, "x", 0, &chunk, true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
    }

    fn snapshot_fs(fs: &FlashFs, flash: &MemFlash) -> BTreeMap<String, Vec<u8>> {
        fn collect(fs: &FlashFs, flash: &MemFlash, dir: &str, out: &mut BTreeMap<String, Vec<u8>>) {
            let mut items: Vec<(String, bool, usize)> = Vec::new();
            fs.list(dir, &mut |name, st| {
                let full = if dir.is_empty() {
                    String::from(name)
                } else {
                    format!("{dir}/{name}")
                };
                items.push((full, st.is_dir, st.size));
                Ok(())
            })
            .unwrap();
            for (path, is_dir, size) in items {
                if is_dir {
                    out.insert(format!("{path}/"), Vec::new());
                    collect(fs, flash, &path, out);
                } else {
                    let mut buf = vec![0u8; size];
                    let n = fs.read_at(flash, &path, 0, &mut buf).unwrap();
                    buf.truncate(n);
                    out.insert(path, buf);
                }
            }
        }
        let mut out = BTreeMap::new();
        collect(fs, flash, "", &mut out);
        out
    }

    fn apply_model_write(model: &mut BTreeMap<String, Vec<u8>>, path: &str, data: &[u8]) {
        model.insert(String::from(path), data.to_vec());
    }

    #[test]
    fn resequence_record_validation_and_round_trip() {
        let mut buf = [0u8; MAX_SECTOR_RECORD_BYTES];
        let padded = encode_record(5, RecordKind::Write, "cfg", b"v1", &mut buf).unwrap();
        assert_eq!(
            resequence_record(&mut buf[..padded], 0),
            Err(FlashFsError::InvalidLength)
        );
        let res_len = resequence_record(&mut buf[..padded], 99).unwrap();
        assert_eq!(res_len, padded);
        let dec = decode_record(&buf[..padded]).unwrap();
        assert_eq!(dec.seq, 99);
        assert_eq!(dec.data, b"v1");

        buf[RECORD_HEADER_SIZE + 3] ^= 0xFF;
        assert_eq!(
            resequence_record(&mut buf[..padded], 100),
            Err(FlashFsError::CorruptCrc)
        );
    }

    #[test]
    fn wear_leveling_stress_50_plus_full_flash_cycles_and_edge_cases() {
        // 8 sectors (32 KiB). Write >60 full-flash equivalents (> 60 * 32 KiB) verifying GC rotation & integrity.
        let mut flash = MemFlash::new(8);
        let mut fs = FlashFs::format(&mut flash).unwrap();
        let mut model = BTreeMap::new();

        fs.mkdir(&mut flash, "www").unwrap();
        model.insert(String::from("www/"), Vec::new());
        fs.mkdir(&mut flash, "conf").unwrap();
        model.insert(String::from("conf/"), Vec::new());

        let total_volume_bytes = 8 * SECTOR_SIZE;
        let target_bytes = 64 * total_volume_bytes;
        let mut bytes_written = 0usize;
        let mut iter = 0usize;

        while bytes_written < target_bytes || fs.gc_count() < 55 {
            let slot = iter % 5;
            let val_len = match slot {
                0 => 48,
                1 => 310,
                2 => 640,
                3 => 950,
                _ => 210,
            };
            let payload: Vec<u8> = (0..val_len)
                .map(|k| ((iter + k * 7) & 0xFF) as u8)
                .collect();
            let path = match slot {
                0 => "conf/hostname",
                1 => "www/index.html",
                2 => "conf/wifi.conf",
                3 => "www/app.js",
                _ => "conf/temp.txt",
            };
            fs.write_at(&mut flash, path, 0, &payload, true, false)
                .unwrap();
            apply_model_write(&mut model, path, &payload);
            if slot == 4 && iter % 10 == 9 {
                fs.remove(&mut flash, path).unwrap();
                model.remove(path);
            }
            bytes_written += val_len.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            iter += 1;
        }

        assert!(fs.gc_count() >= 55, "gc_count={}", fs.gc_count());
        for s in 0..8 {
            let gen = fs.sector_erase_gen(s).unwrap();
            assert!(gen >= 5, "sector {s} erase_gen={gen} did not wear-rotate");
        }
        assert_eq!(snapshot_fs(&fs, &flash), model);

        let remounted = FlashFs::mount(&flash).unwrap();
        assert_eq!(snapshot_fs(&remounted, &flash), model);

        // N = 2 minimal flash configuration: compaction within 1 active + 1 spare sector (victim == head_sector)
        let mut flash2 = MemFlash::new(2);
        let mut fs2 = FlashFs::format(&mut flash2).unwrap();
        for i in 0..35u8 {
            fs2.write_at(&mut flash2, "state", 0, &[i; 200], true, false)
                .unwrap();
        }
        assert!(fs2.gc_count() >= 2);
        let mut check_buf = [0u8; 256];
        assert_eq!(
            fs2.read_at(&flash2, "state", 0, &mut check_buf).unwrap(),
            200
        );
        assert_eq!(&check_buf[..200], &[34u8; 200]);

        // Bin-packing ping-pong guard on 3 sectors: two 3328B files leave 512B free per sector,
        // third 1024B write exercises loop bound returning Err(NoSpace) without hanging.
        let mut flash3 = MemFlash::new(3);
        let mut fs3 = FlashFs::format(&mut flash3).unwrap();
        fs3.write_at(&mut flash3, "big0", 0, &[b'0'; 3200], true, false)
            .unwrap();
        fs3.write_at(&mut flash3, "big1", 0, &[b'1'; 3200], true, false)
            .unwrap();
        assert_eq!(
            fs3.write_at(&mut flash3, "big2", 0, &[b'2'; 900], true, false),
            Err(FlashFsError::NoSpace)
        );

        // Exercise invalid sector reclamation & HAL error paths during reclaim / GC
        let mut f_invalid = MemFlash::new(3);
        let mut fs_inv = FlashFs::format(&mut f_invalid).unwrap();
        fs_inv
            .write_at(&mut f_invalid, "x", 0, &[b'A'; 1800], true, false)
            .unwrap();
        fs_inv
            .write_at(&mut f_invalid, "x", 0, &[b'B'; 1800], true, false)
            .unwrap();
        f_invalid.data[2 * SECTOR_SIZE] = 0x00; // corrupt spare sector header
        let mut fs_inv_re = FlashFs::mount(&f_invalid).unwrap();
        f_invalid.fail_erase = true;
        assert_eq!(
            fs_inv_re.write_at(&mut f_invalid, "x", 0, &[b'C'; 1800], true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        f_invalid.fail_erase = false;
        fs_inv_re
            .write_at(&mut f_invalid, "x", 0, &[b'C'; 1800], true, false)
            .unwrap();

        // Exercise GC read / program / erase error propagation
        let mut f_gc_err = MemFlash::new(3);
        let mut fs_ge = FlashFs::format(&mut f_gc_err).unwrap();
        fs_ge
            .write_at(&mut f_gc_err, "live", 0, &[b'K'; 1900], true, false)
            .unwrap();
        let pad_rec = vec![b'Z'; 1500];
        fs_ge
            .write_at(&mut f_gc_err, "churn", 0, &pad_rec, true, false)
            .unwrap();
        fs_ge
            .write_at(&mut f_gc_err, "churn", 0, &pad_rec, true, false)
            .unwrap();
        fs_ge
            .write_at(&mut f_gc_err, "pad", 0, &[b'p'; 300], true, false)
            .unwrap();
        let saved_gc = f_gc_err.data.clone();

        let pad_write = vec![b'Z'; 1900];
        // Fail read during copy_live_records inside GC
        f_gc_err.fail_read = true;
        assert_eq!(
            fs_ge.write_at(&mut f_gc_err, "churn", 0, &pad_write, true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        // Fail program during allocate_head_sector in GC
        f_gc_err = MemFlash::from_bytes(saved_gc.clone());
        let mut fs_ge2 = FlashFs::mount(&f_gc_err).unwrap();
        f_gc_err.fail_program = true;
        assert_eq!(
            fs_ge2.write_at(&mut f_gc_err, "churn", 0, &pad_write, true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        // Fail erase_sector(victim) at end of GC, leaving 0 erased sectors in RAM -> retry hits best_erased == None -> NoSpace
        f_gc_err = MemFlash::from_bytes(saved_gc.clone());
        let mut fs_ge3 = FlashFs::mount(&f_gc_err).unwrap();
        f_gc_err.fail_erase = true;
        assert_eq!(
            fs_ge3.write_at(&mut f_gc_err, "churn", 0, &pad_write, true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
        f_gc_err.fail_erase = false;
        assert_eq!(
            fs_ge3.write_at(&mut f_gc_err, "churn", 0, &pad_write, true, false),
            Err(FlashFsError::NoSpace)
        );
        // Fail program mid-copy_live_records (program_call index 1 = first copied record page)
        f_gc_err = MemFlash::from_bytes(saved_gc);
        let mut fs_ge4 = FlashFs::mount(&f_gc_err).unwrap();
        f_gc_err.fail_program_at = Some((1, 64));
        assert_eq!(
            fs_ge4.write_at(&mut f_gc_err, "churn", 0, &pad_write, true, false),
            Err(FlashFsError::Hal(HalError::IoError))
        );
    }

    fn verify_all_power_cuts<Op>(
        base_bytes: &[u8],
        before_model: &BTreeMap<String, Vec<u8>>,
        after_model: &BTreeMap<String, Vec<u8>>,
        mut run_op: Op,
    ) where
        Op: FnMut(&mut FlashFs, &mut MemFlash) -> Result<(), FlashFsError>,
    {
        // Clean run to count program_page and erase_sector calls
        let mut probe = MemFlash::from_bytes(base_bytes.to_vec());
        let mut fs_probe = FlashFs::mount(&probe).unwrap();
        run_op(&mut fs_probe, &mut probe).unwrap();
        let total_progs = probe.program_calls;
        let total_erases = probe.erase_calls;

        // Cut at EVERY program_page call and multiple partial-byte boundaries (0, 1, 12, 128, 255)
        for p_idx in 0..total_progs {
            for &partial in &[0usize, 1, 12, 128, 255] {
                let mut f = MemFlash::from_bytes(base_bytes.to_vec());
                f.fail_program_at = Some((p_idx, partial));
                let mut fs = FlashFs::mount(&f).unwrap();
                let res = run_op(&mut fs, &mut f);
                assert_eq!(res, Err(FlashFsError::Hal(HalError::IoError)));

                let mut rec = FlashFs::mount(&f).unwrap();
                let got = snapshot_fs(&rec, &f);
                assert!(
                    got == *before_model || got == *after_model,
                    "power cut at prog={p_idx} partial={partial} corrupted state"
                );
                // Recovery must allow subsequent committed mutations cleanly
                let mut clean = MemFlash::from_bytes(f.data);
                rec.write_at(&mut clean, "probe", 0, b"ok", true, false)
                    .unwrap();
                let final_fs = FlashFs::mount(&clean).unwrap();
                let mut check = [0u8; 4];
                assert_eq!(final_fs.read_at(&clean, "probe", 0, &mut check), Ok(2));
                assert_eq!(&check[..2], b"ok");
            }
        }

        // Cut at EVERY erase_sector call (both untouched and partial corrupt header)
        for e_idx in 0..total_erases {
            for &corrupt_hdr in &[false, true] {
                let mut f = MemFlash::from_bytes(base_bytes.to_vec());
                f.fail_erase_at = Some((e_idx, corrupt_hdr));
                let mut fs = FlashFs::mount(&f).unwrap();
                let res = run_op(&mut fs, &mut f);
                assert_eq!(res, Err(FlashFsError::Hal(HalError::IoError)));

                let mut rec = FlashFs::mount(&f).unwrap();
                let got = snapshot_fs(&rec, &f);
                assert!(
                    got == *before_model || got == *after_model,
                    "power cut at erase={e_idx} corrupt={corrupt_hdr} corrupted state"
                );
                let mut clean = MemFlash::from_bytes(f.data);
                rec.write_at(&mut clean, "probe", 0, b"ok", true, false)
                    .unwrap();
                let final_fs = FlashFs::mount(&clean).unwrap();
                let mut check = [0u8; 4];
                assert_eq!(final_fs.read_at(&clean, "probe", 0, &mut check), Ok(2));
                assert_eq!(&check[..2], b"ok");
            }
        }
    }

    #[test]
    fn power_loss_fault_injection_at_every_page_and_erase() {
        // 1. Multi-page write_at overwrite across 4 pages (650B -> 950B), plus mkdir and remove
        let mut f1 = MemFlash::new(4);
        let mut fs1 = FlashFs::format(&mut f1).unwrap();
        fs1.mkdir(&mut f1, "cfg").unwrap();
        fs1.write_at(&mut f1, "cfg/old.txt", 0, b"bye", true, false)
            .unwrap();
        let initial_bin = vec![b'A'; 650];
        fs1.write_at(&mut f1, "cfg/state.bin", 0, &initial_bin, true, false)
            .unwrap();
        let before1 = snapshot_fs(&fs1, &f1);

        let updated_bin = vec![b'B'; 950];
        let mut after_write = before1.clone();
        apply_model_write(&mut after_write, "cfg/state.bin", &updated_bin);
        verify_all_power_cuts(&f1.data, &before1, &after_write, |fs, flash| {
            fs.write_at(flash, "cfg/state.bin", 0, &updated_bin, true, false)?;
            Ok(())
        });

        let mut after_mkdir = before1.clone();
        after_mkdir.insert(String::from("extra/"), Vec::new());
        verify_all_power_cuts(&f1.data, &before1, &after_mkdir, |fs, flash| {
            fs.mkdir(flash, "extra")
        });

        let mut after_rm = before1.clone();
        after_rm.remove("cfg/old.txt");
        verify_all_power_cuts(&f1.data, &before1, &after_rm, |fs, flash| {
            fs.remove(flash, "cfg/old.txt")
        });

        // 2. Full spare-sector GC cycle (cuts at gc_dst header, copied record pages, erase_sector(victim))
        let mut f_spare = MemFlash::new(4);
        let mut fs_sp = FlashFs::format(&mut f_spare).unwrap();
        fs_sp
            .write_at(&mut f_spare, "keep1", 0, &[b'K'; 400], true, false)
            .unwrap();
        fs_sp
            .write_at(&mut f_spare, "churn", 0, &[b'1'; 1800], true, false)
            .unwrap();
        fs_sp
            .write_at(&mut f_spare, "churn", 0, &[b'2'; 1800], true, false)
            .unwrap();
        fs_sp
            .write_at(&mut f_spare, "keep2", 0, &[b'M'; 1800], true, false)
            .unwrap();
        // Now 3 sectors active, 1 spare erased, head has < 1800B -> next write triggers spare-sector GC!
        let before_sp = snapshot_fs(&fs_sp, &f_spare);
        let new_churn = vec![b'3'; 1800];
        let mut after_sp = before_sp.clone();
        apply_model_write(&mut after_sp, "churn", &new_churn);
        verify_all_power_cuts(&f_spare.data, &before_sp, &after_sp, |fs, flash| {
            fs.write_at(flash, "churn", 0, &new_churn, true, false)?;
            Ok(())
        });

        // 3. Full fast-path GC cycle (head_sector already has >= victim_live free bytes!)
        let mut f_fast = MemFlash::new(3);
        let mut fs_fa = FlashFs::format(&mut f_fast).unwrap();
        fs_fa
            .write_at(&mut f_fast, "keep", 0, b"pinned", true, false)
            .unwrap();
        // Fill rest of sector 0 with overwrites leaving ~256B dead churn, spill into sector 1 keeping sector 1 light (<= 1500B)
        for i in 0..14u8 {
            fs_fa
                .write_at(&mut f_fast, "spin", 0, &[i; 10], true, false)
                .unwrap();
        }
        // Now next 256B write spills into sector 1 (erased_count == 1). Fill sector 1 slightly leaving ~1000B free while victim 0 only has "keep" (256B)!
        fs_fa
            .write_at(&mut f_fast, "spin", 0, &[b'S'; 1500], true, false)
            .unwrap();
        let before_fast = snapshot_fs(&fs_fa, &f_fast);
        // Updating "spin" non-truncated after filling sector 1 up or writing 1800B when head has 2048B free triggers GC fast-path on sector 0 (256B live)!
        // Top up sector 1 so 1280B free (256B < 1280B < 1800B)!
        fs_fa
            .write_at(&mut f_fast, "small", 0, &[b'T'; 600], true, false)
            .unwrap();
        let before_fast2 = snapshot_fs(&fs_fa, &f_fast);
        let final_spin = vec![b'F'; 1400];
        let mut after_fast = before_fast2.clone();
        apply_model_write(&mut after_fast, "spin", &final_spin);
        let _ = before_fast;
        verify_all_power_cuts(&f_fast.data, &before_fast2, &after_fast, |fs, flash| {
            fs.write_at(flash, "spin", 0, &final_spin, true, false)?;
            Ok(())
        });
    }
}
