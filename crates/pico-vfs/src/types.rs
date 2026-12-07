use pico_hal_traits::HalError;

/// Maximum normalized VFS path length in UTF-8 bytes.
pub const MAX_PATH_LEN: usize = 128;

/// Maximum single path segment (file or directory name) length in UTF-8 bytes.
pub const MAX_NAME_LEN: usize = 32;

/// Uniform error type returned by VFS, RamFS, and `/dev/*` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsError {
    NotFound,
    PermissionDenied,
    InvalidInput,
    AlreadyExists,
    IsDirectory,
    NotDirectory,
    NotEmpty,
    NoSpace,
    Busy,
    BrokenPipe,
    IoError,
}

impl VfsError {
    /// Returns a concise human-readable error message.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotFound => "not found",
            Self::PermissionDenied => "permission denied",
            Self::InvalidInput => "invalid input",
            Self::AlreadyExists => "already exists",
            Self::IsDirectory => "is a directory",
            Self::NotDirectory => "not a directory",
            Self::NotEmpty => "directory not empty",
            Self::NoSpace => "no space left",
            Self::Busy => "resource busy",
            Self::BrokenPipe => "broken pipe",
            Self::IoError => "i/o error",
        }
    }
}

impl From<HalError> for VfsError {
    fn from(err: HalError) -> Self {
        match err {
            HalError::InvalidPin
            | HalError::InvalidChannel
            | HalError::InvalidValue
            | HalError::InvalidAddress
            | HalError::Unaligned
            | HalError::OutOfBounds => Self::InvalidInput,
            HalError::Busy => Self::Busy,
            HalError::NotSupported => Self::PermissionDenied,
            HalError::IoError => Self::IoError,
        }
    }
}

/// Access mode passed when opening a VFS file or device node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenFlags {
    Read,
    WriteTruncate,
    WriteAppend,
    ReadWrite,
}

impl OpenFlags {
    /// Returns true if the open mode permits reading.
    pub fn allows_read(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    /// Returns true if the open mode permits writing.
    pub fn allows_write(self) -> bool {
        matches!(
            self,
            Self::WriteTruncate | Self::WriteAppend | Self::ReadWrite
        )
    }
}

/// Classification of a VFS node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    File,
    Directory,
    Device,
}

/// Metadata returned by `Vfs::stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub kind: NodeKind,
    pub size: usize,
    pub readable: bool,
    pub writable: bool,
}

/// Single directory entry emitted by `Vfs::list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    name: [u8; MAX_NAME_LEN],
    name_len: usize,
    pub kind: NodeKind,
    pub size: usize,
}

impl DirEntry {
    /// Creates an empty placeholder directory entry.
    const EMPTY: Self = Self {
        name: [0; MAX_NAME_LEN],
        name_len: 0,
        kind: NodeKind::File,
        size: 0,
    };

    /// Constructs a directory entry from a short known ASCII name without validation error.
    pub(crate) fn from_static(name: &'static str) -> Self {
        let len = name.len().min(MAX_NAME_LEN);
        let mut buf = [0u8; MAX_NAME_LEN];
        for (dst, &src) in buf.iter_mut().zip(name.as_bytes().iter()).take(len) {
            *dst = src;
        }
        Self {
            name: buf,
            name_len: len,
            kind: NodeKind::Directory,
            size: 0,
        }
    }

    /// Constructs a directory entry validating that `name` fits within [`MAX_NAME_LEN`].
    pub fn new(name: &str, kind: NodeKind, size: usize) -> Result<Self, VfsError> {
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err(VfsError::InvalidInput);
        }
        let mut buf = [0u8; MAX_NAME_LEN];
        for (dst, &src) in buf.iter_mut().zip(name.as_bytes().iter()) {
            *dst = src;
        }
        Ok(Self {
            name: buf,
            name_len: name.len(),
            kind,
            size,
        })
    }

    /// Returns the entry's UTF-8 basename.
    pub fn name(&self) -> &str {
        let slice = self.name.get(..self.name_len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }
}

/// Destination sink receiving directory entries during `list` calls.
pub trait DirSink {
    fn push(&mut self, entry: DirEntry) -> Result<(), VfsError>;
}

/// Fixed-capacity stack-allocated directory listing sink.
pub struct ArrayDirSink<const N: usize> {
    entries: [DirEntry; N],
    len: usize,
}

impl<const N: usize> Default for ArrayDirSink<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> ArrayDirSink<N> {
    /// Creates an empty fixed-capacity directory sink.
    pub const fn new() -> Self {
        Self {
            entries: [DirEntry::EMPTY; N],
            len: 0,
        }
    }

    /// Returns the collected entries as a slice.
    pub fn entries(&self) -> &[DirEntry] {
        self.entries.get(..self.len).unwrap_or(&[])
    }

    /// Returns the number of collected entries.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns true when no entries have been pushed.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<const N: usize> DirSink for ArrayDirSink<N> {
    fn push(&mut self, entry: DirEntry) -> Result<(), VfsError> {
        if self.len >= N {
            return Err(VfsError::NoSpace);
        }
        for (idx, slot) in self.entries.iter_mut().enumerate() {
            if idx == self.len {
                *slot = entry;
            }
        }
        self.len += 1;
        Ok(())
    }
}

/// Filesystem mount interface implemented by `/tmp` (`RamFs`) and `/etc` (`pico-flashfs`).
pub trait MountFs {
    fn stat(&self, rel_path: &str) -> Result<FileStat, VfsError>;
    fn list(&self, rel_path: &str, sink: &mut dyn DirSink) -> Result<(), VfsError>;
    fn read_at(&self, rel_path: &str, offset: usize, dst: &mut [u8]) -> Result<usize, VfsError>;
    fn write_at(
        &mut self,
        rel_path: &str,
        offset: usize,
        data: &[u8],
        truncate: bool,
        append: bool,
    ) -> Result<usize, VfsError>;
    fn mkdir(&mut self, rel_path: &str) -> Result<(), VfsError>;
    fn remove(&mut self, rel_path: &str) -> Result<(), VfsError>;
    fn usage_bytes(&self) -> (usize, usize);
}
