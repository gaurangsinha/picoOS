use crate::types::{DirEntry, DirSink, FileStat, MountFs, NodeKind, VfsError, MAX_PATH_LEN};

/// Block size in bytes used by the `/tmp` in-RAM filesystem.
pub const TMP_BLOCK_SIZE: usize = 256;

/// Number of blocks in the `/tmp` in-RAM filesystem (`64 * 256 = 16,384` bytes).
pub const TMP_NUM_BLOCKS: usize = 64;

/// Total byte capacity of the `/tmp` RamFS (`16 KB`).
pub const TMP_MAX_BYTES: usize = TMP_BLOCK_SIZE * TMP_NUM_BLOCKS;

/// Maximum number of files and subdirectories stored in `/tmp`.
pub const TMP_MAX_NODES: usize = 32;

const NONE_BLOCK: u8 = 0xFF;

#[derive(Clone, Copy)]
struct RamNode {
    active: bool,
    kind: NodeKind,
    path: [u8; MAX_PATH_LEN],
    path_len: usize,
    first_block: u8,
    size: usize,
}

impl RamNode {
    fn path_str(&self) -> &str {
        let slice = self.path.get(..self.path_len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    fn set_path(&mut self, rel_path: &str) -> Result<(), VfsError> {
        if rel_path.len() > MAX_PATH_LEN {
            return Err(VfsError::InvalidInput);
        }
        for (dst, &src) in self.path.iter_mut().zip(rel_path.as_bytes().iter()) {
            *dst = src;
        }
        self.path_len = rel_path.len();
        Ok(())
    }
}

/// Bounded 16 KB in-RAM filesystem mounted at `/tmp`.
pub struct RamFs {
    nodes: [RamNode; TMP_MAX_NODES],
    data: [[u8; TMP_BLOCK_SIZE]; TMP_NUM_BLOCKS],
    next_block: [u8; TMP_NUM_BLOCKS],
    used_blocks: [bool; TMP_NUM_BLOCKS],
}

impl Default for RamFs {
    fn default() -> Self {
        Self::new()
    }
}

impl RamFs {
    /// Creates an empty 16 KB `/tmp` RamFS.
    pub const fn new() -> Self {
        Self {
            nodes: [const {
                RamNode {
                    active: false,
                    kind: NodeKind::File,
                    path: [0; MAX_PATH_LEN],
                    path_len: 0,
                    first_block: NONE_BLOCK,
                    size: 0,
                }
            }; TMP_MAX_NODES],
            data: [[0; TMP_BLOCK_SIZE]; TMP_NUM_BLOCKS],
            next_block: [NONE_BLOCK; TMP_NUM_BLOCKS],
            used_blocks: [false; TMP_NUM_BLOCKS],
        }
    }

    fn find_node(&self, rel_path: &str) -> Option<(usize, RamNode)> {
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.active && node.path_str() == rel_path {
                return Some((idx, *node));
            }
        }
        None
    }

    fn ensure_parent_exists(&self, rel_path: &str) -> Result<(), VfsError> {
        let Some((parent, _)) = rel_path.rsplit_once('/') else {
            return Ok(());
        };
        let Some((_, parent_node)) = self.find_node(parent) else {
            return Err(VfsError::NotFound);
        };
        if parent_node.kind != NodeKind::Directory {
            return Err(VfsError::NotDirectory);
        }
        Ok(())
    }

    fn has_children(&self, dir_path: &str) -> bool {
        for node in &self.nodes {
            if !node.active {
                continue;
            }
            if let Some((parent, _)) = node.path_str().rsplit_once('/') {
                if parent == dir_path {
                    return true;
                }
            }
        }
        false
    }

    fn free_block_count(&self) -> usize {
        let mut free = 0usize;
        for &used in &self.used_blocks {
            if !used {
                free += 1;
            }
        }
        free
    }

    fn used_block_count(&self) -> usize {
        TMP_NUM_BLOCKS - self.free_block_count()
    }

    fn alloc_one_block(&mut self) -> u8 {
        let mut chosen = NONE_BLOCK;
        for (idx, (used, next)) in self
            .used_blocks
            .iter_mut()
            .zip(self.next_block.iter_mut())
            .enumerate()
        {
            if !*used {
                *used = true;
                *next = NONE_BLOCK;
                for (b_idx, blk) in self.data.iter_mut().enumerate() {
                    if b_idx == idx {
                        blk.fill(0);
                    }
                }
                chosen = idx as u8;
                break;
            }
        }
        chosen
    }

    fn set_next_block(&mut self, block_idx: u8, next: u8) {
        for (idx, slot) in self.next_block.iter_mut().enumerate() {
            if idx == usize::from(block_idx) {
                *slot = next;
            }
        }
    }

    fn next_block_of(&self, block_idx: u8) -> u8 {
        let mut result = NONE_BLOCK;
        for (idx, &next) in self.next_block.iter().enumerate() {
            if idx == usize::from(block_idx) {
                result = next;
                break;
            }
        }
        result
    }

    fn free_chain(&mut self, mut cur: u8) {
        while cur != NONE_BLOCK {
            let next = self.next_block_of(cur);
            for (idx, (used, nxt)) in self
                .used_blocks
                .iter_mut()
                .zip(self.next_block.iter_mut())
                .enumerate()
            {
                if idx == usize::from(cur) {
                    *used = false;
                    *nxt = NONE_BLOCK;
                }
            }
            cur = next;
        }
    }

    fn chain_block_count(&self, mut cur: u8) -> usize {
        let mut count = 0usize;
        while cur != NONE_BLOCK {
            count += 1;
            cur = self.next_block_of(cur);
        }
        count
    }

    fn ensure_chain_len(&mut self, first: u8, needed_blocks: usize) -> u8 {
        if needed_blocks == 0 {
            return first;
        }
        let mut head = first;
        if head == NONE_BLOCK {
            head = self.alloc_one_block();
        }
        let mut cur = head;
        let mut have = 1usize;
        while have < needed_blocks {
            let nxt = self.next_block_of(cur);
            if nxt != NONE_BLOCK {
                cur = nxt;
            } else {
                let new_blk = self.alloc_one_block();
                self.set_next_block(cur, new_blk);
                cur = new_blk;
            }
            have += 1;
        }
        head
    }

    fn block_at_index(&self, mut cur: u8, block_ordinal: usize) -> u8 {
        let mut step = 0usize;
        while step < block_ordinal {
            cur = self.next_block_of(cur);
            step += 1;
        }
        cur
    }

    fn read_block_slice(&self, block_idx: u8, in_block_off: usize, dst: &mut [u8]) -> usize {
        let mut copied = 0usize;
        for (idx, blk) in self.data.iter().enumerate() {
            if idx == usize::from(block_idx) {
                for (d, &s) in dst.iter_mut().zip(blk.iter().skip(in_block_off)) {
                    *d = s;
                    copied += 1;
                }
                break;
            }
        }
        copied
    }

    fn write_block_slice(&mut self, block_idx: u8, in_block_off: usize, src: &[u8]) -> usize {
        let mut written = 0usize;
        for (idx, blk) in self.data.iter_mut().enumerate() {
            if idx == usize::from(block_idx) {
                for (d, &s) in blk.iter_mut().skip(in_block_off).zip(src.iter()) {
                    *d = s;
                    written += 1;
                }
                break;
            }
        }
        written
    }

    fn create_file_slot(&mut self, rel_path: &str) -> Result<usize, VfsError> {
        for (idx, node) in self.nodes.iter_mut().enumerate() {
            if !node.active {
                node.set_path(rel_path)?;
                node.active = true;
                node.kind = NodeKind::File;
                node.first_block = NONE_BLOCK;
                node.size = 0;
                return Ok(idx);
            }
        }
        Err(VfsError::NoSpace)
    }

    fn update_node(&mut self, target_idx: usize, first_block: u8, size: usize) {
        for (idx, node) in self.nodes.iter_mut().enumerate() {
            if idx == target_idx {
                node.first_block = first_block;
                node.size = size;
            }
        }
    }
}

impl MountFs for RamFs {
    fn stat(&self, rel_path: &str) -> Result<FileStat, VfsError> {
        if rel_path.is_empty() {
            return Ok(FileStat {
                kind: NodeKind::Directory,
                size: 0,
                readable: true,
                writable: false,
            });
        }
        let Some((_, node)) = self.find_node(rel_path) else {
            return Err(VfsError::NotFound);
        };
        Ok(FileStat {
            kind: node.kind,
            size: node.size,
            readable: true,
            writable: node.kind == NodeKind::File,
        })
    }

    fn list(&self, rel_path: &str, sink: &mut dyn DirSink) -> Result<(), VfsError> {
        if !rel_path.is_empty() {
            let Some((_, dir_node)) = self.find_node(rel_path) else {
                return Err(VfsError::NotFound);
            };
            if dir_node.kind != NodeKind::Directory {
                return Err(VfsError::NotDirectory);
            }
        }

        for node in &self.nodes {
            if !node.active {
                continue;
            }
            let p = node.path_str();
            let child_name = match p.rsplit_once('/') {
                None => {
                    if rel_path.is_empty() {
                        Some(p)
                    } else {
                        None
                    }
                }
                Some((parent, name)) => {
                    if parent == rel_path {
                        Some(name)
                    } else {
                        None
                    }
                }
            };
            if let Some(name) = child_name {
                sink.push(DirEntry::new(name, node.kind, node.size)?)?;
            }
        }
        Ok(())
    }

    fn read_at(&self, rel_path: &str, offset: usize, dst: &mut [u8]) -> Result<usize, VfsError> {
        if rel_path.is_empty() {
            return Err(VfsError::IsDirectory);
        }
        let Some((_, node)) = self.find_node(rel_path) else {
            return Err(VfsError::NotFound);
        };
        if node.kind == NodeKind::Directory {
            return Err(VfsError::IsDirectory);
        }
        if offset >= node.size || dst.is_empty() {
            return Ok(0);
        }

        let remaining = node.size - offset;
        let to_read = dst.len().min(remaining);
        let mut total_read = 0usize;
        let mut cur_pos = offset;

        while total_read < to_read {
            let block_idx = self.block_at_index(node.first_block, cur_pos / TMP_BLOCK_SIZE);
            let in_block = cur_pos % TMP_BLOCK_SIZE;
            let want = to_read - total_read;
            let out_slice = dst
                .get_mut(total_read..total_read + want)
                .unwrap_or(&mut []);
            let n = self.read_block_slice(block_idx, in_block, out_slice);
            total_read += n;
            cur_pos += n;
        }
        Ok(total_read)
    }

    fn write_at(
        &mut self,
        rel_path: &str,
        offset: usize,
        data: &[u8],
        truncate: bool,
        append: bool,
    ) -> Result<usize, VfsError> {
        if rel_path.is_empty() {
            return Err(VfsError::IsDirectory);
        }
        self.ensure_parent_exists(rel_path)?;

        let existing = self.find_node(rel_path);
        let (node_idx, old_first, old_size) = match existing {
            Some((idx, node)) => {
                if node.kind == NodeKind::Directory {
                    return Err(VfsError::IsDirectory);
                }
                (Some(idx), node.first_block, node.size)
            }
            None => (None, NONE_BLOCK, 0),
        };

        let write_offset = if append {
            old_size
        } else if truncate {
            0
        } else {
            offset
        };

        let Some(write_end) = write_offset.checked_add(data.len()) else {
            return Err(VfsError::NoSpace);
        };
        let new_size = if truncate {
            write_end
        } else {
            old_size.max(write_end)
        };
        let needed_blocks = new_size.div_ceil(TMP_BLOCK_SIZE);
        let old_blocks = self.chain_block_count(old_first);
        let extra_needed = if truncate {
            needed_blocks
        } else {
            needed_blocks.saturating_sub(old_blocks)
        };
        let reclaimable = if truncate { old_blocks } else { 0 };
        if extra_needed > self.free_block_count() + reclaimable {
            return Err(VfsError::NoSpace);
        }

        let target_idx = match node_idx {
            Some(idx) => idx,
            None => self.create_file_slot(rel_path)?,
        };

        let base_first = if truncate {
            self.free_chain(old_first);
            NONE_BLOCK
        } else {
            old_first
        };

        let new_first = self.ensure_chain_len(base_first, needed_blocks);
        let mut written = 0usize;
        let mut cur_pos = write_offset;
        while written < data.len() {
            let block_idx = self.block_at_index(new_first, cur_pos / TMP_BLOCK_SIZE);
            let in_block = cur_pos % TMP_BLOCK_SIZE;
            let src = data.get(written..).unwrap_or(&[]);
            let n = self.write_block_slice(block_idx, in_block, src);
            written += n;
            cur_pos += n;
        }

        self.update_node(target_idx, new_first, new_size);
        Ok(written)
    }

    fn mkdir(&mut self, rel_path: &str) -> Result<(), VfsError> {
        if rel_path.is_empty() || self.find_node(rel_path).is_some() {
            return Err(VfsError::AlreadyExists);
        }
        self.ensure_parent_exists(rel_path)?;
        for node in &mut self.nodes {
            if !node.active {
                node.set_path(rel_path)?;
                node.active = true;
                node.kind = NodeKind::Directory;
                node.first_block = NONE_BLOCK;
                node.size = 0;
                return Ok(());
            }
        }
        Err(VfsError::NoSpace)
    }

    fn remove(&mut self, rel_path: &str) -> Result<(), VfsError> {
        if rel_path.is_empty() {
            return Err(VfsError::PermissionDenied);
        }
        let Some((target_idx, target_node)) = self.find_node(rel_path) else {
            return Err(VfsError::NotFound);
        };
        if target_node.kind == NodeKind::Directory && self.has_children(rel_path) {
            return Err(VfsError::NotEmpty);
        }
        self.free_chain(target_node.first_block);
        for (idx, node) in self.nodes.iter_mut().enumerate() {
            if idx == target_idx {
                node.active = false;
                node.first_block = NONE_BLOCK;
                node.size = 0;
            }
        }
        Ok(())
    }

    fn usage_bytes(&self) -> (usize, usize) {
        (self.used_block_count() * TMP_BLOCK_SIZE, TMP_MAX_BYTES)
    }
}
