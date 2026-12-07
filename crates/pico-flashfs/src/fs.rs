use pico_hal_traits::FlashDevice;

use crate::codec::{
    decode_record, padded_record_len, read_record_header_from_flash, resequence_record,
    seal_record_in_place, validate_rel_path, write_record_pages, FlashFsError, RecordKind,
    SectorHeader, MAX_PATH_LEN, MAX_SECTOR_RECORD_BYTES, PAGE_SIZE, RECORD_HEADER_SIZE,
    SECTOR_DATA_OFFSET, SECTOR_SIZE,
};

/// Minimum sector count required (1 active data sector + 1 reserved GC spare sector).
pub const MIN_SECTORS: usize = 2;

/// Maximum flash sectors managed by [`FlashFs`] (256 × 4 KiB = 1 MiB).
pub const MAX_SECTORS: usize = 256;

/// Maximum live file and directory entries tracked in the fixed-size RAM index.
pub const MAX_INDEX_ENTRIES: usize = 64;

/// Metadata snapshot for a file or directory stored inside [`FlashFs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashStat {
    pub is_dir: bool,
    pub size: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectorState {
    Erased,
    Active,
    Invalid,
}

#[derive(Clone, Copy)]
struct SectorMeta {
    state: SectorState,
    erase_gen: u32,
    sector_seq: u32,
    write_offset: u16,
}

const EMPTY_SECTOR: SectorMeta = SectorMeta {
    state: SectorState::Erased,
    erase_gen: 0,
    sector_seq: 0,
    write_offset: SECTOR_DATA_OFFSET as u16,
};

#[derive(Clone, Copy)]
struct IndexEntry {
    active: bool,
    is_dir: bool,
    path: [u8; MAX_PATH_LEN],
    path_len: u8,
    seq: u32,
    sector: u16,
    offset: u16,
    padded_len: u16,
    data_len: u16,
}

const EMPTY_ENTRY: IndexEntry = IndexEntry {
    active: false,
    is_dir: false,
    path: [0; MAX_PATH_LEN],
    path_len: 0,
    seq: 0,
    sector: 0,
    offset: 0,
    padded_len: 0,
    data_len: 0,
};

impl IndexEntry {
    fn path_str(&self) -> &str {
        let slice = self.path.get(..usize::from(self.path_len)).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    fn set_path(&mut self, rel_path: &str) {
        self.path.fill(0);
        self.path_len = u8::try_from(rel_path.len()).unwrap_or(0);
        for (dst, &src) in self.path.iter_mut().zip(rel_path.as_bytes().iter()) {
            *dst = src;
        }
    }
}

/// Power-loss-safe, log-structured `#![no_std]` flash filesystem for `/etc`.
pub struct FlashFs {
    num_sectors: usize,
    sectors: [SectorMeta; MAX_SECTORS],
    entries: [IndexEntry; MAX_INDEX_ENTRIES],
    head_sector: usize,
    next_sector_seq: u32,
    next_record_seq: u32,
    gc_count: u32,
}

impl FlashFs {
    const fn empty(num_sectors: usize) -> Self {
        Self {
            num_sectors,
            sectors: [EMPTY_SECTOR; MAX_SECTORS],
            entries: [EMPTY_ENTRY; MAX_INDEX_ENTRIES],
            head_sector: 0,
            next_sector_seq: 1,
            next_record_seq: 1,
            gc_count: 0,
        }
    }

    /// Erases all sectors and formats a fresh empty [`FlashFs`] volume.
    pub fn format<F: FlashDevice>(flash: &mut F) -> Result<Self, FlashFsError> {
        let num_sectors = flash_sector_count(flash)?;
        for s in 0..num_sectors {
            flash.erase_sector(s * SECTOR_SIZE)?;
        }
        SectorHeader {
            erase_gen: 1,
            sector_seq: 1,
        }
        .write_to_flash(flash, 0)?;

        let mut fs = Self::empty(num_sectors);
        fs.set_sector_meta(
            0,
            SectorMeta {
                state: SectorState::Active,
                erase_gen: 1,
                sector_seq: 1,
                write_offset: SECTOR_DATA_OFFSET as u16,
            },
        );
        fs.next_sector_seq = 2;
        Ok(fs)
    }

    /// Scans all flash sectors, ignores torn tails cleanly, and rebuilds the in-RAM index.
    pub fn mount<F: FlashDevice>(flash: &F) -> Result<Self, FlashFsError> {
        let num_sectors = flash_sector_count(flash)?;
        let mut fs = Self::empty(num_sectors);
        let mut active_list = [0u16; MAX_SECTORS];
        let mut active_count = 0usize;
        let mut max_sector_seq = 0u32;

        for s in 0..num_sectors {
            match SectorHeader::read_from_flash(flash, s) {
                Ok(hdr) => {
                    fs.set_sector_meta(
                        s,
                        SectorMeta {
                            state: SectorState::Active,
                            erase_gen: hdr.erase_gen,
                            sector_seq: hdr.sector_seq,
                            write_offset: SECTOR_DATA_OFFSET as u16,
                        },
                    );
                    set_u16_at(&mut active_list, active_count, s as u16);
                    active_count += 1;
                    max_sector_seq = max_sector_seq.max(hdr.sector_seq);
                }
                Err(FlashFsError::Erased) => {}
                Err(FlashFsError::InvalidMagic | FlashFsError::CorruptCrc) => {
                    fs.set_sector_meta(
                        s,
                        SectorMeta {
                            state: SectorState::Invalid,
                            erase_gen: 0,
                            sector_seq: 0,
                            write_offset: SECTOR_SIZE as u16,
                        },
                    );
                }
                Err(err) => return Err(err),
            }
        }

        if active_count == 0 {
            return Err(FlashFsError::Unformatted);
        }

        fs.sort_active_sectors(&mut active_list, active_count);
        if active_count == num_sectors {
            let aborted = usize::from(slice_u16_at(&active_list, active_count - 1));
            let mut meta = fs.sector_meta(aborted);
            meta.state = SectorState::Invalid;
            fs.set_sector_meta(aborted, meta);
            active_count -= 1;
        }
        let mut max_record_seq = 0u32;
        let mut rec_buf = [0u8; MAX_SECTOR_RECORD_BYTES];

        for idx in 0..active_count {
            let s = usize::from(slice_u16_at(&active_list, idx));
            let mut off = SECTOR_DATA_OFFSET;
            let mut write_off = SECTOR_SIZE;
            while off < SECTOR_SIZE {
                match read_record_header_from_flash(flash, s, off) {
                    Err(FlashFsError::Erased) => {
                        write_off = off;
                        break;
                    }
                    Err(FlashFsError::Hal(err)) => return Err(FlashFsError::Hal(err)),
                    Err(_) => break,
                    Ok(hdr) => {
                        let padded = hdr.padded_len();
                        if off + padded > SECTOR_SIZE {
                            break;
                        }
                        let slice = rec_buf.get_mut(..padded).unwrap_or(&mut []);
                        flash.read(s * SECTOR_SIZE + off, slice)?;
                        let Ok(rec) = decode_record(slice) else {
                            break;
                        };
                        max_record_seq = max_record_seq.max(rec.seq);
                        fs.apply_record(
                            rec.kind,
                            rec.path,
                            rec.seq,
                            s,
                            off,
                            rec.padded_len,
                            rec.data.len(),
                        )?;
                        off += padded;
                    }
                }
            }
            let mut meta = fs.sector_meta(s);
            meta.write_offset = write_off as u16;
            fs.set_sector_meta(s, meta);
        }

        fs.head_sector = usize::from(slice_u16_at(&active_list, active_count - 1));
        fs.next_sector_seq = max_sector_seq + 1;
        fs.next_record_seq = max_record_seq + 1;
        Ok(fs)
    }

    /// Mounts an existing [`FlashFs`] volume or formats `flash` when unformatted.
    pub fn mount_or_format<F: FlashDevice>(flash: &mut F) -> Result<Self, FlashFsError> {
        match Self::mount(flash) {
            Ok(fs) => Ok(fs),
            Err(FlashFsError::Unformatted) => Self::format(flash),
            Err(err) => Err(err),
        }
    }

    /// Returns metadata for `rel_path` (`""` refers to the root directory).
    pub fn stat(&self, rel_path: &str) -> Result<FlashStat, FlashFsError> {
        if rel_path.is_empty() {
            return Ok(FlashStat {
                is_dir: true,
                size: 0,
            });
        }
        validate_rel_path(rel_path)?;
        let Some(idx) = self.find_entry(rel_path) else {
            return Err(FlashFsError::NotFound);
        };
        let entry = self.entry_at(idx);
        Ok(FlashStat {
            is_dir: entry.is_dir,
            size: usize::from(entry.data_len),
        })
    }

    /// Visits every direct child of directory `rel_path` (`""` for mount root).
    pub fn list(
        &self,
        rel_path: &str,
        visitor: &mut dyn FnMut(&str, FlashStat) -> Result<(), FlashFsError>,
    ) -> Result<(), FlashFsError> {
        if !rel_path.is_empty() {
            validate_rel_path(rel_path)?;
            let Some(dir_idx) = self.find_entry(rel_path) else {
                return Err(FlashFsError::NotFound);
            };
            if !self.entry_at(dir_idx).is_dir {
                return Err(FlashFsError::NotADirectory);
            }
        }

        for entry in &self.entries {
            if !entry.active {
                continue;
            }
            let path = entry.path_str();
            let child = if rel_path.is_empty() {
                if path.contains('/') {
                    None
                } else {
                    Some(path)
                }
            } else {
                path.strip_prefix(rel_path)
                    .and_then(|rest| rest.strip_prefix('/'))
            };
            if let Some(name) = child {
                if !name.contains('/') {
                    let stat = FlashStat {
                        is_dir: entry.is_dir,
                        size: usize::from(entry.data_len),
                    };
                    visitor(name, stat)?;
                }
            }
        }
        Ok(())
    }

    /// Reads up to `dst.len()` bytes of `rel_path` starting at `offset` directly from flash.
    pub fn read_at<F: FlashDevice>(
        &self,
        flash: &F,
        rel_path: &str,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<usize, FlashFsError> {
        validate_rel_path(rel_path)?;
        let Some(idx) = self.find_entry(rel_path) else {
            return Err(FlashFsError::NotFound);
        };
        let entry = self.entry_at(idx);
        if entry.is_dir {
            return Err(FlashFsError::IsADirectory);
        }
        let data_len = usize::from(entry.data_len);
        if offset >= data_len || dst.is_empty() {
            return Ok(0);
        }
        let to_read = dst.len().min(data_len - offset);
        let flash_off = usize::from(entry.sector) * SECTOR_SIZE
            + usize::from(entry.offset)
            + RECORD_HEADER_SIZE
            + usize::from(entry.path_len)
            + offset;
        let out_slice = dst.get_mut(..to_read).unwrap_or(&mut []);
        flash.read(flash_off, out_slice)?;
        Ok(to_read)
    }

    /// Writes `data` to `rel_path` (creating if absent), appending a sealed page-aligned record.
    pub fn write_at<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        rel_path: &str,
        offset: usize,
        data: &[u8],
        truncate: bool,
        append: bool,
    ) -> Result<usize, FlashFsError> {
        validate_rel_path(rel_path)?;
        let existing = self.find_entry(rel_path);
        let cur_len = match existing {
            Some(idx) => {
                let e = self.entry_at(idx);
                if e.is_dir {
                    return Err(FlashFsError::IsADirectory);
                }
                usize::from(e.data_len)
            }
            None => {
                self.validate_parent_dir(rel_path)?;
                if self.find_free_entry().is_none() {
                    return Err(FlashFsError::NoSpace);
                }
                0
            }
        };

        let start = if append { cur_len } else { offset };
        if start > MAX_SECTOR_RECORD_BYTES || data.len() > MAX_SECTOR_RECORD_BYTES {
            return Err(FlashFsError::InvalidLength);
        }
        let end = start + data.len();
        let new_len = if truncate { end } else { cur_len.max(end) };
        let padded = padded_record_len(RecordKind::Write, rel_path.len(), new_len)?;
        self.ensure_space(flash, padded)?;

        let mut buf = [0u8; MAX_SECTOR_RECORD_BYTES];
        let payload_off = RECORD_HEADER_SIZE + rel_path.len();
        if !truncate && cur_len > 0 {
            let idx = self.find_entry(rel_path).unwrap_or(0);
            let e = self.entry_at(idx);
            let old_flash_off = usize::from(e.sector) * SECTOR_SIZE
                + usize::from(e.offset)
                + RECORD_HEADER_SIZE
                + usize::from(e.path_len);
            let old_dst = buf
                .get_mut(payload_off..payload_off + cur_len)
                .unwrap_or(&mut []);
            flash.read(old_flash_off, old_dst)?;
        }
        for (dst, &src) in buf.iter_mut().skip(payload_off + start).zip(data.iter()) {
            *dst = src;
        }
        let seq = self.next_record_seq;
        let _ = seal_record_in_place(&mut buf, seq, RecordKind::Write, rel_path, new_len);
        self.append_sealed_record(flash, &buf, padded)?;
        self.next_record_seq += 1;

        let head = self.head_sector;
        let rec_off = usize::from(self.sector_meta(head).write_offset) - padded;
        let _ = self.apply_record(
            RecordKind::Write,
            rel_path,
            seq,
            head,
            rec_off,
            padded,
            new_len,
        );
        Ok(data.len())
    }

    /// Creates a directory at `rel_path`, failing if it exists or its parent directory is missing.
    pub fn mkdir<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        rel_path: &str,
    ) -> Result<(), FlashFsError> {
        validate_rel_path(rel_path)?;
        if self.find_entry(rel_path).is_some() {
            return Err(FlashFsError::AlreadyExists);
        }
        self.validate_parent_dir(rel_path)?;
        if self.find_free_entry().is_none() {
            return Err(FlashFsError::NoSpace);
        }
        let padded = PAGE_SIZE;
        self.ensure_space(flash, padded)?;

        let mut buf = [0u8; MAX_SECTOR_RECORD_BYTES];
        let seq = self.next_record_seq;
        let _ = seal_record_in_place(&mut buf, seq, RecordKind::Mkdir, rel_path, 0);
        self.append_sealed_record(flash, &buf, padded)?;
        self.next_record_seq += 1;

        let head = self.head_sector;
        let rec_off = usize::from(self.sector_meta(head).write_offset) - padded;
        self.apply_record(RecordKind::Mkdir, rel_path, seq, head, rec_off, padded, 0)
    }

    /// Appends a tombstone removing file or empty directory `rel_path`.
    pub fn remove<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        rel_path: &str,
    ) -> Result<(), FlashFsError> {
        validate_rel_path(rel_path)?;
        let Some(idx) = self.find_entry(rel_path) else {
            return Err(FlashFsError::NotFound);
        };
        if self.entry_at(idx).is_dir && self.has_children(rel_path) {
            return Err(FlashFsError::DirectoryNotEmpty);
        }
        let padded = PAGE_SIZE;
        self.ensure_space(flash, padded)?;

        let mut buf = [0u8; MAX_SECTOR_RECORD_BYTES];
        let seq = self.next_record_seq;
        let _ = seal_record_in_place(&mut buf, seq, RecordKind::Delete, rel_path, 0);
        self.append_sealed_record(flash, &buf, padded)?;
        self.next_record_seq += 1;
        self.mark_inactive(idx);
        Ok(())
    }

    /// Erases all sectors cleanly, leaving an empty formatted filesystem (factory reset).
    pub fn erase_all<F: FlashDevice>(&mut self, flash: &mut F) -> Result<(), FlashFsError> {
        *self = Self::format(flash)?;
        Ok(())
    }

    /// Returns `(active_sectors, total_sectors)`.
    pub fn sector_usage(&self) -> (usize, usize) {
        let mut active = 0usize;
        for s in 0..self.num_sectors {
            if self.sector_meta(s).state == SectorState::Active {
                active += 1;
            }
        }
        (active, self.num_sectors)
    }

    /// Returns `(live_payload_bytes, total_usable_record_capacity)`.
    pub fn usage_bytes(&self) -> (usize, usize) {
        let mut used = 0usize;
        for entry in &self.entries {
            if entry.active {
                used += usize::from(entry.padded_len);
            }
        }
        let total = (self.num_sectors - 1) * MAX_SECTOR_RECORD_BYTES;
        (used, total)
    }

    /// Returns the number of live files and directories tracked in the RAM index.
    pub fn entry_count(&self) -> usize {
        self.entries.iter().filter(|e| e.active).count()
    }

    /// Returns cumulative garbage-collection sector erasures performed since mount/format.
    pub fn gc_count(&self) -> u32 {
        self.gc_count
    }

    /// Returns the erase generation recorded for `sector`, or `None` if out of range.
    pub fn sector_erase_gen(&self, sector: usize) -> Option<u32> {
        if sector >= self.num_sectors {
            return None;
        }
        Some(self.sector_meta(sector).erase_gen)
    }

    fn ensure_space<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        needed: usize,
    ) -> Result<(), FlashFsError> {
        self.reclaim_invalid_sectors(flash)?;
        for _ in 0..=self.num_sectors {
            let head = self.sector_meta(self.head_sector);
            let free_in_head = SECTOR_SIZE - usize::from(head.write_offset);
            if free_in_head >= needed {
                return Ok(());
            }
            let (erased_count, best_erased) = self.pick_best_erased_sector();
            let Some(spare) = best_erased else {
                return Err(FlashFsError::NoSpace);
            };
            if erased_count >= 2 {
                self.allocate_head_sector(flash, spare)?;
            } else {
                self.gc_one_sector(flash, spare)?;
            }
        }
        Err(FlashFsError::NoSpace)
    }

    fn reclaim_invalid_sectors<F: FlashDevice>(
        &mut self,
        flash: &mut F,
    ) -> Result<(), FlashFsError> {
        for s in 0..self.num_sectors {
            let mut meta = self.sector_meta(s);
            if meta.state == SectorState::Invalid {
                flash.erase_sector(s * SECTOR_SIZE)?;
                meta.state = SectorState::Erased;
                meta.sector_seq = 0;
                meta.write_offset = SECTOR_DATA_OFFSET as u16;
                self.set_sector_meta(s, meta);
            }
        }
        Ok(())
    }

    fn pick_best_erased_sector(&self) -> (usize, Option<usize>) {
        let mut count = 0usize;
        let mut best: Option<usize> = None;
        let mut best_gen = u32::MAX;
        for s in 0..self.num_sectors {
            let meta = self.sector_meta(s);
            if meta.state == SectorState::Erased {
                count += 1;
                if best.is_none() || meta.erase_gen < best_gen {
                    best = Some(s);
                    best_gen = meta.erase_gen;
                }
            }
        }
        (count, best)
    }

    fn allocate_head_sector<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        target: usize,
    ) -> Result<(), FlashFsError> {
        let prev_gen = self.sector_meta(target).erase_gen;
        let hdr = SectorHeader {
            erase_gen: prev_gen.saturating_add(1),
            sector_seq: self.next_sector_seq,
        };
        hdr.write_to_flash(flash, target)?;
        self.set_sector_meta(
            target,
            SectorMeta {
                state: SectorState::Active,
                erase_gen: hdr.erase_gen,
                sector_seq: hdr.sector_seq,
                write_offset: SECTOR_DATA_OFFSET as u16,
            },
        );
        self.head_sector = target;
        self.next_sector_seq += 1;
        Ok(())
    }

    fn sector_live_bytes(&self, sector: usize) -> usize {
        let mut total = 0usize;
        for entry in &self.entries {
            if entry.active && usize::from(entry.sector) == sector {
                total += usize::from(entry.padded_len);
            }
        }
        total
    }

    fn pick_victim_sector(&self) -> (usize, usize) {
        let active_count = self.sector_usage().0;
        let mut victim = self.head_sector;
        let mut best_live = usize::MAX;
        let mut best_score = usize::MAX;
        let mut best_seq = u32::MAX;
        for s in 0..self.num_sectors {
            let meta = self.sector_meta(s);
            if meta.state != SectorState::Active {
                continue;
            }
            if active_count > 1 && s == self.head_sector {
                continue;
            }
            let live = self.sector_live_bytes(s);
            if live >= MAX_SECTOR_RECORD_BYTES {
                continue;
            }
            let wear_penalty = (meta.erase_gen as usize).saturating_mul(512);
            let score = live.saturating_add(wear_penalty);
            let tie_older = score == best_score && meta.sector_seq < best_seq;
            if score < best_score || tie_older {
                victim = s;
                best_live = live;
                best_score = score;
                best_seq = meta.sector_seq;
            }
        }
        (victim, best_live)
    }

    fn copy_live_records<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        src_sector: usize,
    ) -> Result<(), FlashFsError> {
        let mut buf = [0u8; MAX_SECTOR_RECORD_BYTES];
        for idx in 0..MAX_INDEX_ENTRIES {
            let mut entry = self.entry_at(idx);
            if !entry.active || usize::from(entry.sector) != src_sector {
                continue;
            }
            let padded = usize::from(entry.padded_len);
            let src_off = src_sector * SECTOR_SIZE + usize::from(entry.offset);
            let slice = buf.get_mut(..padded).unwrap_or(&mut []);
            flash.read(src_off, slice)?;
            let new_seq = self.next_record_seq;
            let _ = resequence_record(slice, new_seq);
            self.append_sealed_record(flash, &buf, padded)?;
            self.next_record_seq += 1;

            let head = self.head_sector;
            let new_off = usize::from(self.sector_meta(head).write_offset) - padded;
            entry.seq = new_seq;
            entry.sector = head as u16;
            entry.offset = new_off as u16;
            self.set_entry(idx, entry);
        }
        Ok(())
    }

    fn gc_one_sector<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        spare_sector: usize,
    ) -> Result<(), FlashFsError> {
        let (victim, victim_live) = self.pick_victim_sector();
        if victim_live >= MAX_SECTOR_RECORD_BYTES {
            return Err(FlashFsError::NoSpace);
        }
        let free_in_head =
            SECTOR_SIZE - usize::from(self.sector_meta(self.head_sector).write_offset);
        let can_append_to_head = victim != self.head_sector && free_in_head >= victim_live;
        if !can_append_to_head {
            self.allocate_head_sector(flash, spare_sector)?;
        }
        self.copy_live_records(flash, victim)?;
        flash.erase_sector(victim * SECTOR_SIZE)?;
        let erase_gen = self.sector_meta(victim).erase_gen;
        self.set_sector_meta(
            victim,
            SectorMeta {
                state: SectorState::Erased,
                erase_gen,
                sector_seq: 0,
                write_offset: SECTOR_DATA_OFFSET as u16,
            },
        );
        self.gc_count += 1;
        Ok(())
    }

    fn append_sealed_record<F: FlashDevice>(
        &mut self,
        flash: &mut F,
        buf: &[u8; MAX_SECTOR_RECORD_BYTES],
        padded: usize,
    ) -> Result<(), FlashFsError> {
        let head = self.head_sector;
        let mut meta = self.sector_meta(head);
        let write_off = usize::from(meta.write_offset);
        let record_slice = buf.get(..padded).unwrap_or(&[]);
        write_record_pages(flash, head, write_off, record_slice)?;
        meta.write_offset = (write_off + padded) as u16;
        self.set_sector_meta(head, meta);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_record(
        &mut self,
        kind: RecordKind,
        path: &str,
        seq: u32,
        sector: usize,
        offset: usize,
        padded_len: usize,
        data_len: usize,
    ) -> Result<(), FlashFsError> {
        let existing = self.find_entry(path);
        match kind {
            RecordKind::Delete => {
                if let Some(idx) = existing {
                    self.mark_inactive(idx);
                }
                Ok(())
            }
            RecordKind::Write | RecordKind::Mkdir => {
                let slot_idx = match existing {
                    Some(idx) => idx,
                    None => match self.find_free_entry() {
                        Some(idx) => idx,
                        None => return Err(FlashFsError::NoSpace),
                    },
                };
                let mut entry = EMPTY_ENTRY;
                entry.active = true;
                entry.is_dir = kind == RecordKind::Mkdir;
                entry.set_path(path);
                entry.seq = seq;
                entry.sector = sector as u16;
                entry.offset = offset as u16;
                entry.padded_len = padded_len as u16;
                entry.data_len = data_len as u16;
                self.set_entry(slot_idx, entry);
                Ok(())
            }
        }
    }

    fn validate_parent_dir(&self, rel_path: &str) -> Result<(), FlashFsError> {
        let Some((parent, _)) = rel_path.rsplit_once('/') else {
            return Ok(());
        };
        let Some(idx) = self.find_entry(parent) else {
            return Err(FlashFsError::NotFound);
        };
        if !self.entry_at(idx).is_dir {
            return Err(FlashFsError::NotADirectory);
        }
        Ok(())
    }

    fn has_children(&self, dir_path: &str) -> bool {
        for entry in &self.entries {
            if !entry.active {
                continue;
            }
            if let Some(rest) = entry.path_str().strip_prefix(dir_path) {
                if rest.starts_with('/') {
                    return true;
                }
            }
        }
        false
    }

    fn find_entry(&self, rel_path: &str) -> Option<usize> {
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.active && entry.path_str() == rel_path {
                return Some(idx);
            }
        }
        None
    }

    fn find_free_entry(&self) -> Option<usize> {
        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.active {
                return Some(idx);
            }
        }
        None
    }

    fn entry_at(&self, idx: usize) -> IndexEntry {
        let [first, ..] = &self.entries;
        *self.entries.get(idx).unwrap_or(first)
    }

    fn set_entry(&mut self, target: usize, entry: IndexEntry) {
        for (idx, slot) in self.entries.iter_mut().enumerate() {
            if idx == target {
                *slot = entry;
            }
        }
    }

    fn mark_inactive(&mut self, target: usize) {
        for (idx, slot) in self.entries.iter_mut().enumerate() {
            if idx == target {
                slot.active = false;
            }
        }
    }

    fn sector_meta(&self, idx: usize) -> SectorMeta {
        let [first, ..] = &self.sectors;
        *self.sectors.get(idx).unwrap_or(first)
    }

    fn set_sector_meta(&mut self, target: usize, meta: SectorMeta) {
        for (idx, slot) in self.sectors.iter_mut().enumerate() {
            if idx == target {
                *slot = meta;
            }
        }
    }

    fn sort_active_sectors(&self, active_list: &mut [u16; MAX_SECTORS], active_count: usize) {
        for i in 1..active_count {
            let key_sec = slice_u16_at(active_list, i);
            let key_seq = self.sector_meta(usize::from(key_sec)).sector_seq;
            let mut j = i;
            while j > 0 {
                let prev_sec = slice_u16_at(active_list, j - 1);
                let prev_seq = self.sector_meta(usize::from(prev_sec)).sector_seq;
                if prev_seq <= key_seq {
                    break;
                }
                set_u16_at(active_list, j, prev_sec);
                j -= 1;
            }
            set_u16_at(active_list, j, key_sec);
        }
    }
}

fn flash_sector_count<F: FlashDevice>(flash: &F) -> Result<usize, FlashFsError> {
    let total = flash.total_size();
    if !total.is_multiple_of(SECTOR_SIZE) {
        return Err(FlashFsError::InvalidLength);
    }
    let n = total / SECTOR_SIZE;
    if !(MIN_SECTORS..=MAX_SECTORS).contains(&n) {
        return Err(FlashFsError::InvalidLength);
    }
    Ok(n)
}

fn slice_u16_at(arr: &[u16; MAX_SECTORS], idx: usize) -> u16 {
    let [first, ..] = arr;
    *arr.get(idx).unwrap_or(first)
}

fn set_u16_at(arr: &mut [u16; MAX_SECTORS], target: usize, val: u16) {
    for (idx, slot) in arr.iter_mut().enumerate() {
        if idx == target {
            *slot = val;
        }
    }
}
