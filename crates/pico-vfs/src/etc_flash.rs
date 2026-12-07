use pico_flashfs::{FlashFs, FlashFsError, FlashStat};
use pico_hal_traits::{FlashDevice, HalError};

use crate::types::{DirEntry, DirSink, FileStat, MountFs, NodeKind, VfsError};

/// Single dynamic wrapper coercing `&mut dyn FlashDevice` cleanly so [`FlashFs`] compiles once in `pico-vfs`.
pub(crate) struct DynFlashMut<'a>(pub &'a mut dyn FlashDevice);

impl FlashDevice for DynFlashMut<'_> {
    fn total_size(&self) -> usize {
        self.0.total_size()
    }

    fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError> {
        self.0.read(offset, buf)
    }

    fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError> {
        self.0.program_page(offset, data)
    }

    fn erase_sector(&mut self, offset: usize) -> Result<(), HalError> {
        self.0.erase_sector(offset)
    }
}

/// Maps typed [`FlashFsError`] codes into uniform VFS errors.
pub fn map_flashfs_err(err: FlashFsError) -> VfsError {
    match err {
        FlashFsError::NotFound | FlashFsError::Unformatted | FlashFsError::Erased => {
            VfsError::NotFound
        }
        FlashFsError::AlreadyExists => VfsError::AlreadyExists,
        FlashFsError::NotADirectory => VfsError::NotDirectory,
        FlashFsError::IsADirectory => VfsError::IsDirectory,
        FlashFsError::DirectoryNotEmpty => VfsError::NotEmpty,
        FlashFsError::NoSpace => VfsError::NoSpace,
        FlashFsError::InvalidPath | FlashFsError::InvalidLength | FlashFsError::BufferTooSmall => {
            VfsError::InvalidInput
        }
        FlashFsError::Hal(e) => VfsError::from(e),
        FlashFsError::InvalidMagic | FlashFsError::CorruptCrc | FlashFsError::InvalidKind => {
            VfsError::IoError
        }
    }
}

fn stat_from_flash(stat: FlashStat) -> FileStat {
    if stat.is_dir {
        FileStat {
            kind: NodeKind::Directory,
            size: 0,
            readable: true,
            writable: false,
        }
    } else {
        FileStat {
            kind: NodeKind::File,
            size: stat.size,
            readable: true,
            writable: true,
        }
    }
}

pub(crate) fn stat_flashfs(fs: &FlashFs, rel: &str) -> Result<FileStat, VfsError> {
    let st = fs.stat(rel).map_err(map_flashfs_err)?;
    Ok(stat_from_flash(st))
}

pub(crate) fn list_flashfs(
    fs: &FlashFs,
    rel: &str,
    sink: &mut dyn DirSink,
) -> Result<(), VfsError> {
    let mut push_err: Option<VfsError> = None;
    fs.list(rel, &mut |name, st| {
        let kind = if st.is_dir {
            NodeKind::Directory
        } else {
            NodeKind::File
        };
        let entry = match DirEntry::new(name, kind, st.size) {
            Ok(e) => e,
            Err(e) => {
                push_err = Some(e);
                return Err(FlashFsError::NoSpace);
            }
        };
        if let Err(e) = sink.push(entry) {
            push_err = Some(e);
            return Err(FlashFsError::NoSpace);
        }
        Ok(())
    })
    .map_err(|e| push_err.unwrap_or_else(|| map_flashfs_err(e)))
}

/// Temporary [`MountFs`] adapter pairing an in-RAM [`FlashFs`] index with a [`FlashDevice`].
pub struct FlashMount<'a> {
    fs: &'a mut FlashFs,
    flash: DynFlashMut<'a>,
}

impl<'a> FlashMount<'a> {
    /// Creates a [`MountFs`] view backed by `fs` and `flash`.
    pub fn new(fs: &'a mut FlashFs, flash: &'a mut dyn FlashDevice) -> Self {
        Self {
            fs,
            flash: DynFlashMut(flash),
        }
    }
}

impl MountFs for FlashMount<'_> {
    fn stat(&self, rel_path: &str) -> Result<FileStat, VfsError> {
        stat_flashfs(self.fs, rel_path)
    }

    fn list(&self, rel_path: &str, sink: &mut dyn DirSink) -> Result<(), VfsError> {
        list_flashfs(self.fs, rel_path, sink)
    }

    fn read_at(&self, rel_path: &str, offset: usize, dst: &mut [u8]) -> Result<usize, VfsError> {
        self.fs
            .read_at(&self.flash, rel_path, offset, dst)
            .map_err(map_flashfs_err)
    }

    fn write_at(
        &mut self,
        rel_path: &str,
        offset: usize,
        data: &[u8],
        truncate: bool,
        append: bool,
    ) -> Result<usize, VfsError> {
        self.fs
            .write_at(&mut self.flash, rel_path, offset, data, truncate, append)
            .map_err(map_flashfs_err)
    }

    fn mkdir(&mut self, rel_path: &str) -> Result<(), VfsError> {
        self.fs
            .mkdir(&mut self.flash, rel_path)
            .map_err(map_flashfs_err)
    }

    fn remove(&mut self, rel_path: &str) -> Result<(), VfsError> {
        self.fs
            .remove(&mut self.flash, rel_path)
            .map_err(map_flashfs_err)
    }

    fn usage_bytes(&self) -> (usize, usize) {
        self.fs.usage_bytes()
    }
}
