#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod path;
pub mod ramfs;
pub mod types;

pub use path::{normalize_path, VfsPath};
pub use ramfs::{RamFs, TMP_BLOCK_SIZE, TMP_MAX_BYTES, TMP_MAX_NODES, TMP_NUM_BLOCKS};
pub use types::{
    ArrayDirSink, DirEntry, DirSink, FileStat, MountFs, NodeKind, OpenFlags, VfsError,
    MAX_NAME_LEN, MAX_PATH_LEN,
};

/// Maximum number of simultaneously open VFS handles.
pub const MAX_OPEN_FILES: usize = 16;

/// Opaque handle referencing an open VFS file or device node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHandle(u8);

impl FileHandle {
    /// Returns the zero-based slot index (`0..16`).
    pub fn slot_index(&self) -> usize {
        usize::from(self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleMount {
    Bin,
    Tmp,
    Etc,
}

#[derive(Clone, Copy)]
struct OpenHandleSlot {
    active: bool,
    mount: HandleMount,
    rel_path: [u8; MAX_PATH_LEN],
    rel_len: usize,
    flags: OpenFlags,
    offset: usize,
}

impl OpenHandleSlot {
    fn rel_str(&self) -> &str {
        let slice = self.rel_path.get(..self.rel_len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }
}

enum MountRoute<'a> {
    Root,
    Bin(&'a str),
    Tmp(&'a str),
    Etc(&'a str),
    Dev(&'a str),
}

/// Top-level unified VFS router mounting `/bin`, `/tmp`, `/etc`, and `/dev`.
pub struct Vfs {
    tmp: RamFs,
    bin_tools: &'static [&'static str],
    handles: [OpenHandleSlot; MAX_OPEN_FILES],
}

impl Default for Vfs {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl Vfs {
    /// Creates a new VFS instance exposing `bin_tools` under `/bin`.
    pub const fn new(bin_tools: &'static [&'static str]) -> Self {
        let empty_slot = OpenHandleSlot {
            active: false,
            mount: HandleMount::Tmp,
            rel_path: [0; MAX_PATH_LEN],
            rel_len: 0,
            flags: OpenFlags::Read,
            offset: 0,
        };
        Self {
            tmp: RamFs::new(),
            bin_tools,
            handles: [empty_slot; MAX_OPEN_FILES],
        }
    }

    /// Returns `(used_bytes, total_bytes)` for the `/tmp` in-RAM filesystem.
    pub fn tmp_usage(&self) -> (usize, usize) {
        self.tmp.usage_bytes()
    }

    /// Returns metadata for `path` resolved against `cwd`.
    pub fn stat(
        &self,
        cwd: &str,
        path: &str,
        etc: Option<&dyn MountFs>,
    ) -> Result<FileStat, VfsError> {
        let norm = normalize_path(cwd, path)?;
        match route_path(norm.as_str())? {
            MountRoute::Root => Ok(dir_stat()),
            MountRoute::Bin(rel) => self.stat_bin(rel),
            MountRoute::Tmp(rel) => self.tmp.stat(rel),
            MountRoute::Etc(rel) => match etc {
                Some(fs) => fs.stat(rel),
                None => {
                    if rel.is_empty() {
                        Ok(dir_stat())
                    } else {
                        Err(VfsError::NotFound)
                    }
                }
            },
            MountRoute::Dev(rel) => {
                if rel.is_empty() {
                    Ok(dir_stat())
                } else {
                    Err(VfsError::NotFound)
                }
            }
        }
    }

    /// Lists immediate children of directory `path`.
    pub fn list(
        &self,
        cwd: &str,
        path: &str,
        etc: Option<&dyn MountFs>,
        sink: &mut dyn DirSink,
    ) -> Result<(), VfsError> {
        let norm = normalize_path(cwd, path)?;
        match route_path(norm.as_str())? {
            MountRoute::Root => {
                for &name in &["dev", "etc", "tmp", "bin"] {
                    sink.push(DirEntry::from_static(name))?;
                }
                Ok(())
            }
            MountRoute::Bin(rel) => {
                if !rel.is_empty() {
                    return if self.has_bin_tool(rel) {
                        Err(VfsError::NotDirectory)
                    } else {
                        Err(VfsError::NotFound)
                    };
                }
                for &tool in self.bin_tools {
                    sink.push(DirEntry::new(tool, NodeKind::File, tool.len())?)?;
                }
                Ok(())
            }
            MountRoute::Tmp(rel) => self.tmp.list(rel, sink),
            MountRoute::Etc(rel) => match etc {
                Some(fs) => fs.list(rel, sink),
                None => {
                    if rel.is_empty() {
                        Ok(())
                    } else {
                        Err(VfsError::NotFound)
                    }
                }
            },
            MountRoute::Dev(rel) => {
                if rel.is_empty() {
                    Ok(())
                } else {
                    Err(VfsError::NotFound)
                }
            }
        }
    }

    /// Creates directory `path` inside `/tmp` or `/etc`.
    pub fn mkdir(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut dyn MountFs>,
    ) -> Result<(), VfsError> {
        let norm = normalize_path(cwd, path)?;
        match route_path(norm.as_str())? {
            MountRoute::Tmp(rel) => {
                if rel.is_empty() {
                    return Err(VfsError::AlreadyExists);
                }
                self.tmp.mkdir(rel)
            }
            MountRoute::Etc(rel) => match etc {
                Some(fs) => {
                    if rel.is_empty() {
                        return Err(VfsError::AlreadyExists);
                    }
                    fs.mkdir(rel)
                }
                None => Err(VfsError::PermissionDenied),
            },
            MountRoute::Root | MountRoute::Bin(_) | MountRoute::Dev(_) => {
                Err(VfsError::PermissionDenied)
            }
        }
    }

    /// Removes a file or empty directory under `/tmp` or `/etc`.
    pub fn remove(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut dyn MountFs>,
    ) -> Result<(), VfsError> {
        let norm = normalize_path(cwd, path)?;
        match route_path(norm.as_str())? {
            MountRoute::Tmp(rel) => self.tmp.remove(rel),
            MountRoute::Etc(rel) => match etc {
                Some(fs) => fs.remove(rel),
                None => Err(VfsError::PermissionDenied),
            },
            MountRoute::Root | MountRoute::Bin(_) | MountRoute::Dev(_) => {
                Err(VfsError::PermissionDenied)
            }
        }
    }

    /// Opens a file handle under `/bin`, `/tmp`, or `/etc`.
    pub fn open(
        &mut self,
        cwd: &str,
        path: &str,
        flags: OpenFlags,
        etc: Option<&mut dyn MountFs>,
    ) -> Result<FileHandle, VfsError> {
        let norm = normalize_path(cwd, path)?;
        let (mount, rel_str) = match route_path(norm.as_str())? {
            MountRoute::Root | MountRoute::Dev(_) => return Err(VfsError::PermissionDenied),
            MountRoute::Bin(rel) => {
                if flags.allows_write() {
                    return Err(VfsError::PermissionDenied);
                }
                let stat = self.stat_bin(rel)?;
                if stat.kind == NodeKind::Directory {
                    return Err(VfsError::IsDirectory);
                }
                (HandleMount::Bin, rel)
            }
            MountRoute::Tmp(rel) => {
                prepare_mount_open(&mut self.tmp, rel, flags)?;
                (HandleMount::Tmp, rel)
            }
            MountRoute::Etc(rel) => {
                let Some(fs) = etc else {
                    return Err(VfsError::NotFound);
                };
                prepare_mount_open(fs, rel, flags)?;
                (HandleMount::Etc, rel)
            }
        };

        for (idx, slot) in self.handles.iter_mut().enumerate() {
            if !slot.active {
                slot.active = true;
                slot.mount = mount;
                slot.rel_len = rel_str.len();
                for (dst, &src) in slot.rel_path.iter_mut().zip(rel_str.as_bytes().iter()) {
                    *dst = src;
                }
                slot.flags = flags;
                slot.offset = 0;
                return Ok(FileHandle(idx as u8));
            }
        }
        Err(VfsError::NoSpace)
    }

    /// Reads bytes from an open file handle, advancing its sequential cursor.
    pub fn read(
        &mut self,
        handle: FileHandle,
        dst: &mut [u8],
        etc: Option<&dyn MountFs>,
    ) -> Result<usize, VfsError> {
        let slot = self.get_handle(handle)?;
        if !slot.flags.allows_read() {
            return Err(VfsError::PermissionDenied);
        }
        let rel = slot.rel_str();
        let read_len = match slot.mount {
            HandleMount::Bin => read_bin_tool(rel, slot.offset, dst),
            HandleMount::Tmp => self.tmp.read_at(rel, slot.offset, dst)?,
            HandleMount::Etc => {
                let Some(fs) = etc else {
                    return Err(VfsError::NotFound);
                };
                fs.read_at(rel, slot.offset, dst)?
            }
        };
        self.advance_handle_offset(handle, read_len);
        Ok(read_len)
    }

    /// Writes bytes to an open file handle, advancing its sequential cursor.
    pub fn write(
        &mut self,
        handle: FileHandle,
        src: &[u8],
        etc: Option<&mut dyn MountFs>,
    ) -> Result<usize, VfsError> {
        let slot = self.get_handle(handle)?;
        if !slot.flags.allows_write() {
            return Err(VfsError::PermissionDenied);
        }
        let is_append = slot.flags == OpenFlags::WriteAppend;
        let rel = slot.rel_str();
        let written = if slot.mount == HandleMount::Etc {
            let Some(fs) = etc else {
                return Err(VfsError::NotFound);
            };
            fs.write_at(rel, slot.offset, src, false, is_append)?
        } else {
            self.tmp.write_at(rel, slot.offset, src, false, is_append)?
        };
        self.advance_handle_offset(handle, written);
        Ok(written)
    }

    /// Closes an open handle and releases its slot.
    pub fn close(&mut self, handle: FileHandle) -> Result<(), VfsError> {
        let target = handle.slot_index();
        for (idx, slot) in self.handles.iter_mut().enumerate() {
            if idx == target && slot.active {
                slot.active = false;
                slot.offset = 0;
                return Ok(());
            }
        }
        Err(VfsError::NotFound)
    }

    fn stat_bin(&self, rel: &str) -> Result<FileStat, VfsError> {
        if rel.is_empty() {
            return Ok(FileStat {
                kind: NodeKind::Directory,
                size: self.bin_tools.len(),
                readable: true,
                writable: false,
            });
        }
        if self.has_bin_tool(rel) {
            return Ok(FileStat {
                kind: NodeKind::File,
                size: rel.len(),
                readable: true,
                writable: false,
            });
        }
        Err(VfsError::NotFound)
    }

    fn has_bin_tool(&self, name: &str) -> bool {
        self.bin_tools.contains(&name)
    }

    fn get_handle(&self, handle: FileHandle) -> Result<OpenHandleSlot, VfsError> {
        let target = handle.slot_index();
        for (idx, slot) in self.handles.iter().enumerate() {
            if idx == target && slot.active {
                return Ok(*slot);
            }
        }
        Err(VfsError::NotFound)
    }

    fn advance_handle_offset(&mut self, handle: FileHandle, delta: usize) {
        let target = handle.slot_index();
        for (idx, slot) in self.handles.iter_mut().enumerate() {
            if idx == target {
                slot.offset = slot.offset.saturating_add(delta);
            }
        }
    }
}

fn prepare_mount_open(fs: &mut dyn MountFs, rel: &str, flags: OpenFlags) -> Result<(), VfsError> {
    if rel.is_empty() {
        return Err(VfsError::IsDirectory);
    }
    if flags == OpenFlags::WriteTruncate {
        fs.write_at(rel, 0, &[], true, false)?;
        return Ok(());
    }
    if flags.allows_write() {
        match fs.stat(rel) {
            Ok(stat) => {
                if stat.kind == NodeKind::Directory {
                    return Err(VfsError::IsDirectory);
                }
                return Ok(());
            }
            Err(_) => {
                fs.write_at(rel, 0, &[], false, false)?;
                return Ok(());
            }
        }
    }
    let stat = fs.stat(rel)?;
    if stat.kind == NodeKind::Directory {
        return Err(VfsError::IsDirectory);
    }
    Ok(())
}

fn read_bin_tool(name: &str, offset: usize, dst: &mut [u8]) -> usize {
    let bytes = name.as_bytes();
    if offset >= bytes.len() {
        return 0;
    }
    let mut copied = 0usize;
    for (d, &s) in dst.iter_mut().zip(bytes.iter().skip(offset)) {
        *d = s;
        copied += 1;
    }
    copied
}

fn dir_stat() -> FileStat {
    FileStat {
        kind: NodeKind::Directory,
        size: 0,
        readable: true,
        writable: false,
    }
}

fn route_path(norm: &str) -> Result<MountRoute<'_>, VfsError> {
    if norm == "/" {
        return Ok(MountRoute::Root);
    }
    if norm == "/bin" {
        return Ok(MountRoute::Bin(""));
    }
    if let Some(rest) = norm.strip_prefix("/bin/") {
        return Ok(MountRoute::Bin(rest));
    }
    if norm == "/tmp" {
        return Ok(MountRoute::Tmp(""));
    }
    if let Some(rest) = norm.strip_prefix("/tmp/") {
        return Ok(MountRoute::Tmp(rest));
    }
    if norm == "/etc" {
        return Ok(MountRoute::Etc(""));
    }
    if let Some(rest) = norm.strip_prefix("/etc/") {
        return Ok(MountRoute::Etc(rest));
    }
    if norm == "/dev" {
        return Ok(MountRoute::Dev(""));
    }
    if let Some(rest) = norm.strip_prefix("/dev/") {
        return Ok(MountRoute::Dev(rest));
    }
    Err(VfsError::NotFound)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    extern crate std;

    use pico_hal_traits::HalError;

    use super::*;

    #[test]
    fn vfs_error_and_open_flags_cover_all_variants() {
        let errs = [
            (VfsError::NotFound, "not found"),
            (VfsError::PermissionDenied, "permission denied"),
            (VfsError::InvalidInput, "invalid input"),
            (VfsError::AlreadyExists, "already exists"),
            (VfsError::IsDirectory, "is a directory"),
            (VfsError::NotDirectory, "not a directory"),
            (VfsError::NotEmpty, "directory not empty"),
            (VfsError::NoSpace, "no space left"),
            (VfsError::Busy, "resource busy"),
            (VfsError::BrokenPipe, "broken pipe"),
            (VfsError::IoError, "i/o error"),
        ];
        for (err, label) in errs {
            assert_eq!(err.as_str(), label);
        }

        assert_eq!(VfsError::from(HalError::InvalidPin), VfsError::InvalidInput);
        assert_eq!(VfsError::from(HalError::Busy), VfsError::Busy);
        assert_eq!(
            VfsError::from(HalError::NotSupported),
            VfsError::PermissionDenied
        );
        assert_eq!(VfsError::from(HalError::IoError), VfsError::IoError);

        assert!(OpenFlags::Read.allows_read());
        assert!(!OpenFlags::Read.allows_write());
        assert!(!OpenFlags::WriteTruncate.allows_read());
        assert!(OpenFlags::WriteTruncate.allows_write());
        assert!(!OpenFlags::WriteAppend.allows_read());
        assert!(OpenFlags::WriteAppend.allows_write());
        assert!(OpenFlags::ReadWrite.allows_read());
        assert!(OpenFlags::ReadWrite.allows_write());
    }

    #[test]
    fn path_normalization_edge_cases() {
        assert_eq!(normalize_path("/", "").unwrap_err(), VfsError::InvalidInput);
        assert_eq!(
            normalize_path("bad", "x").unwrap_err(),
            VfsError::InvalidInput
        );

        let root = normalize_path("/", "/../../..").unwrap();
        assert_eq!(root.as_str(), "/");
        assert_eq!(root.parent(), "/");
        assert_eq!(root.file_name(), None);

        let etc = normalize_path("/tmp/sub/", "../../etc/./wifi.conf/").unwrap();
        assert_eq!(etc.as_str(), "/etc/wifi.conf");
        assert_eq!(etc.parent(), "/etc");
        assert_eq!(etc.file_name(), Some("wifi.conf"));

        let top = normalize_path("/", "//tmp").unwrap();
        assert_eq!(top.as_str(), "/tmp");
        assert_eq!(top.parent(), "/");
        assert_eq!(top.file_name(), Some("tmp"));

        let rel = normalize_path("/tmp/a", "b/c").unwrap();
        assert_eq!(rel.as_str(), "/tmp/a/b/c");

        let long_seg = "a".repeat(MAX_NAME_LEN + 1);
        assert_eq!(
            normalize_path("/", &long_seg).unwrap_err(),
            VfsError::InvalidInput
        );
        let too_long_path = "/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccccccccc/dddddddddddddddddddddddddddddddd";
        assert_eq!(
            normalize_path("/", too_long_path).unwrap_err(),
            VfsError::InvalidInput
        );
        let bad_cwd = std::format!("/{long_seg}");
        assert_eq!(
            normalize_path(&bad_cwd, "x").unwrap_err(),
            VfsError::InvalidInput
        );
    }

    #[test]
    fn dir_entry_and_sink_limits() {
        assert!(DirEntry::new("", NodeKind::File, 0).is_err());
        let long = "x".repeat(MAX_NAME_LEN + 1);
        assert!(DirEntry::new(&long, NodeKind::File, 0).is_err());

        let mut sink: ArrayDirSink<2> = ArrayDirSink::default();
        assert!(sink.is_empty());
        assert_eq!(sink.len(), 0);
        let e1 = DirEntry::new("a", NodeKind::File, 1).unwrap();
        assert_eq!(e1.name(), "a");
        sink.push(e1).unwrap();
        sink.push(DirEntry::new("b", NodeKind::Directory, 0).unwrap())
            .unwrap();
        assert_eq!(sink.len(), 2);
        assert!(!sink.is_empty());
        assert_eq!(sink.entries().len(), 2);
        assert_eq!(
            sink.push(DirEntry::new("c", NodeKind::File, 0).unwrap()),
            Err(VfsError::NoSpace)
        );
    }

    #[test]
    fn ramfs_lifecycle_multiblock_limits_and_reclaim() {
        let mut fs = RamFs::default();
        assert_eq!(fs.stat("").unwrap().kind, NodeKind::Directory);
        assert_eq!(fs.stat("missing").unwrap_err(), VfsError::NotFound);

        // Parent checks and mkdir errors.
        assert_eq!(fs.mkdir("a/b").unwrap_err(), VfsError::NotFound);
        fs.mkdir("a").unwrap();
        assert_eq!(fs.mkdir("a").unwrap_err(), VfsError::AlreadyExists);
        assert_eq!(fs.mkdir("").unwrap_err(), VfsError::AlreadyExists);
        fs.mkdir("a/b").unwrap();

        // Cannot write or read directories as files.
        assert_eq!(
            fs.write_at("", 0, b"x", true, false).unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            fs.write_at("a", 0, b"x", true, false).unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            fs.read_at("", 0, &mut [0; 4]).unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            fs.read_at("a", 0, &mut [0; 4]).unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            fs.read_at("nope", 0, &mut [0; 4]).unwrap_err(),
            VfsError::NotFound
        );

        // Multi-block write, sparse gap, append, truncate, and partial reads.
        let big = [0x42u8; 600];
        assert_eq!(fs.write_at("a/b/big", 0, &big, true, false), Ok(600));
        assert_eq!(fs.mkdir("a/b/big/sub").unwrap_err(), VfsError::NotDirectory);
        assert_eq!(fs.usage_bytes(), (3 * TMP_BLOCK_SIZE, TMP_MAX_BYTES));

        let mut sink: ArrayDirSink<8> = ArrayDirSink::new();
        fs.list("a/b", &mut sink).unwrap();
        assert_eq!(sink.len(), 1);
        assert_eq!(sink.entries()[0].name(), "big");
        let mut root_sink: ArrayDirSink<8> = ArrayDirSink::new();
        fs.list("", &mut root_sink).unwrap();
        assert_eq!(root_sink.len(), 1);
        assert_eq!(root_sink.entries()[0].name(), "a");
        let mut tiny_sink: ArrayDirSink<0> = ArrayDirSink::new();
        assert_eq!(fs.list("", &mut tiny_sink).unwrap_err(), VfsError::NoSpace);
        assert_eq!(
            fs.list("a/b/big", &mut sink).unwrap_err(),
            VfsError::NotDirectory
        );
        assert_eq!(
            fs.list("missing", &mut sink).unwrap_err(),
            VfsError::NotFound
        );

        let too_long_rel = "x".repeat(MAX_PATH_LEN + 1);
        assert_eq!(
            fs.write_at(&too_long_rel, 0, b"x", true, false)
                .unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(fs.mkdir(&too_long_rel).unwrap_err(), VfsError::InvalidInput);

        // Name > 32 chars stored directly in RamFs triggers DirEntry::new InvalidInput in list().
        let seg33 = "n".repeat(MAX_NAME_LEN + 1);
        fs.write_at(&seg33, 0, b"1", true, false).unwrap();
        assert_eq!(fs.list("", &mut sink).unwrap_err(), VfsError::InvalidInput);
        fs.remove(&seg33).unwrap();

        // Append extra bytes across block boundary, then sparse offset write, then read.
        assert_eq!(fs.write_at("a/b/big", 0, b"TAIL", false, true), Ok(4));
        assert_eq!(fs.stat("a/b/big").unwrap().size, 604);
        assert_eq!(fs.write_at("a/b/big", 610, b"END", false, false), Ok(3));
        assert_eq!(fs.stat("a/b/big").unwrap().size, 613);

        let mut out = [0u8; 700];
        assert_eq!(fs.read_at("a/b/big", 613, &mut out), Ok(0));
        assert_eq!(fs.read_at("a/b/big", 0, &mut []), Ok(0));
        assert_eq!(fs.read_at("a/b/big", 0, &mut out), Ok(613));
        assert_eq!(&out[..600], &big[..]);
        assert_eq!(&out[600..604], b"TAIL");
        assert_eq!(&out[604..610], &[0u8; 6]);
        assert_eq!(&out[610..613], b"END");

        // Overflow checked_add on write_at returns NoSpace.
        assert_eq!(
            fs.write_at("a/b/big", usize::MAX, b"x", false, false)
                .unwrap_err(),
            VfsError::NoSpace
        );

        // Truncate back down reclaims blocks cleanly.
        assert_eq!(fs.write_at("a/b/big", 0, b"hi", true, false), Ok(2));
        assert_eq!(fs.usage_bytes().0, TMP_BLOCK_SIZE);

        // Exceeding 16 KB fails cleanly with NoSpace while leaving existing file intact.
        let too_big = [0x11u8; TMP_MAX_BYTES + 1];
        assert_eq!(
            fs.write_at("a/b/big", 0, &too_big, true, false)
                .unwrap_err(),
            VfsError::NoSpace
        );
        let mut verify = [0u8; 8];
        assert_eq!(fs.read_at("a/b/big", 0, &mut verify), Ok(2));
        assert_eq!(&verify[..2], b"hi");

        // Remove checks: root denied, non-empty dir denied, missing not found, valid remove frees.
        assert_eq!(fs.remove("").unwrap_err(), VfsError::PermissionDenied);
        assert_eq!(fs.remove("missing").unwrap_err(), VfsError::NotFound);
        assert_eq!(fs.remove("a/b").unwrap_err(), VfsError::NotEmpty);
        fs.remove("a/b/big").unwrap();
        fs.remove("a/b").unwrap();
        fs.remove("a").unwrap();
        assert_eq!(fs.usage_bytes(), (0, TMP_MAX_BYTES));

        // Exhaust TMP_MAX_NODES (32).
        for i in 0..TMP_MAX_NODES {
            let name = std::format!("f{i}");
            fs.write_at(&name, 0, b"x", true, false).unwrap();
        }
        assert_eq!(
            fs.write_at("overflow", 0, b"x", true, false).unwrap_err(),
            VfsError::NoSpace
        );
        // Clean out files then exhaust nodes with mkdir as well.
        for i in 0..TMP_MAX_NODES {
            let name = std::format!("f{i}");
            fs.remove(&name).unwrap();
        }
        for i in 0..TMP_MAX_NODES {
            let name = std::format!("d{i}");
            fs.mkdir(&name).unwrap();
        }
        assert_eq!(fs.mkdir("d_overflow").unwrap_err(), VfsError::NoSpace);
    }

    #[test]
    fn vfs_routing_handles_and_etc_mount() {
        static TOOLS: &[&str] = &["ls", "cat"];
        let mut vfs = Vfs::new(TOOLS);
        let _default_vfs = Vfs::default();
        assert_eq!(vfs.tmp_usage(), (0, TMP_MAX_BYTES));

        // Root, /bin, /dev, /etc (unmounted), unknown mount, invalid path errors.
        assert_eq!(vfs.stat("/", "", None).unwrap_err(), VfsError::InvalidInput);
        assert_eq!(vfs.stat("/", "/", None).unwrap().kind, NodeKind::Directory);
        assert_eq!(
            vfs.stat("/", "/bin", None).unwrap().kind,
            NodeKind::Directory
        );
        assert_eq!(vfs.stat("/", "/bin/cat", None).unwrap().size, 3);
        assert_eq!(
            vfs.stat("/", "/bin/nope", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev", None).unwrap().kind,
            NodeKind::Directory
        );
        assert_eq!(
            vfs.stat("/", "/dev/gpio", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/etc", None).unwrap().kind,
            NodeKind::Directory
        );
        assert_eq!(
            vfs.stat("/", "/etc/x", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/unknown", None).unwrap_err(),
            VfsError::NotFound
        );

        let mut sink: ArrayDirSink<8> = ArrayDirSink::new();
        vfs.list("/", "/", None, &mut sink).unwrap();
        assert_eq!(sink.len(), 4);
        assert_eq!(
            vfs.list("/", "", None, &mut sink).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.list("/", "/unknown", None, &mut sink).unwrap_err(),
            VfsError::NotFound
        );
        for cap_err_len in 0..4 {
            let mut s0: ArrayDirSink<0> = ArrayDirSink::new();
            let mut s1: ArrayDirSink<1> = ArrayDirSink::new();
            let mut s2: ArrayDirSink<2> = ArrayDirSink::new();
            let mut s3: ArrayDirSink<3> = ArrayDirSink::new();
            let res = match cap_err_len {
                0 => vfs.list("/", "/", None, &mut s0),
                1 => vfs.list("/", "/", None, &mut s1),
                2 => vfs.list("/", "/", None, &mut s2),
                _ => vfs.list("/", "/", None, &mut s3),
            };
            assert_eq!(res.unwrap_err(), VfsError::NoSpace);
        }

        let mut bin_sink: ArrayDirSink<8> = ArrayDirSink::new();
        vfs.list("/", "/bin", None, &mut bin_sink).unwrap();
        assert_eq!(bin_sink.len(), 2);
        let mut tiny_bin_sink: ArrayDirSink<1> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/bin", None, &mut tiny_bin_sink).unwrap_err(),
            VfsError::NoSpace
        );
        static BAD_TOOLS: &[&str] = &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"];
        let bad_bin_vfs = Vfs::new(BAD_TOOLS);
        assert_eq!(
            bad_bin_vfs
                .list("/", "/bin", None, &mut bin_sink)
                .unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.list("/", "/bin/cat", None, &mut bin_sink).unwrap_err(),
            VfsError::NotDirectory
        );
        assert_eq!(
            vfs.list("/", "/bin/nope", None, &mut bin_sink).unwrap_err(),
            VfsError::NotFound
        );

        let mut empty_sink: ArrayDirSink<4> = ArrayDirSink::new();
        vfs.list("/", "/dev", None, &mut empty_sink).unwrap();
        vfs.list("/", "/etc", None, &mut empty_sink).unwrap();
        assert!(empty_sink.is_empty());
        assert_eq!(
            vfs.list("/", "/dev/x", None, &mut empty_sink).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.list("/", "/etc/x", None, &mut empty_sink).unwrap_err(),
            VfsError::NotFound
        );

        // Open, read, write, close on /bin and /tmp.
        let h_bin = vfs.open("/", "/bin/cat", OpenFlags::Read, None).unwrap();
        assert_eq!(h_bin.slot_index(), 0);
        let mut buf = [0u8; 8];
        assert_eq!(vfs.read(h_bin, &mut buf, None), Ok(3));
        assert_eq!(&buf[..3], b"cat");
        assert_eq!(vfs.read(h_bin, &mut buf, None), Ok(0));
        assert_eq!(
            vfs.write(h_bin, b"x", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        vfs.close(h_bin).unwrap();
        assert_eq!(vfs.close(h_bin).unwrap_err(), VfsError::NotFound);

        assert_eq!(
            vfs.open("/", "/bin", OpenFlags::Read, None).unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            vfs.open("/", "/bin/missing", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.open("/", "/bin/cat", OpenFlags::WriteTruncate, None)
                .unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.open("/", "/", OpenFlags::Read, None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.open("/", "/etc/x", OpenFlags::Read, None).unwrap_err(),
            VfsError::NotFound
        );

        // /tmp open, write, append, read, mkdir, remove, plus invalid path/handle errors.
        assert_eq!(
            vfs.mkdir("/", "", None).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.mkdir("/", "/unknown", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.remove("/", "", None).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.remove("/", "/unknown", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.open("/", "", OpenFlags::Read, None).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.open("/", "/unknown", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.open("/", "/tmp", OpenFlags::Read, None).unwrap_err(),
            VfsError::IsDirectory
        );
        vfs.mkdir("/", "/tmp", None).unwrap_err();
        vfs.mkdir("/", "/tmp/sub", None).unwrap();
        assert_eq!(
            vfs.open("/", "/tmp/sub", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            vfs.open("/", "/tmp/sub", OpenFlags::ReadWrite, None)
                .unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            vfs.open("/", "/tmp/no_parent/f", OpenFlags::ReadWrite, None)
                .unwrap_err(),
            VfsError::NotFound
        );

        // Open 2 handles so closed-handle lookup checks idx != target and active == false.
        let h0 = vfs
            .open("/", "/tmp/sub/h0", OpenFlags::WriteTruncate, None)
            .unwrap();
        let h1 = vfs
            .open("/", "/tmp/sub/h1", OpenFlags::WriteTruncate, None)
            .unwrap();
        vfs.close(h1).unwrap();
        assert_eq!(
            vfs.read(h1, &mut buf, None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(vfs.write(h1, b"x", None).unwrap_err(), VfsError::NotFound);
        assert_eq!(vfs.close(h1).unwrap_err(), VfsError::NotFound);
        assert_eq!(vfs.write(h0, b"a", None), Ok(1));
        vfs.close(h0).unwrap();

        let hw = vfs
            .open("/", "/tmp/sub/hello", OpenFlags::WriteTruncate, None)
            .unwrap();
        assert_eq!(
            vfs.read(hw, &mut buf, None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(vfs.write(hw, b"hello", None), Ok(5));
        assert_eq!(
            vfs.write(hw, &[0u8; TMP_MAX_BYTES + 1], None).unwrap_err(),
            VfsError::NoSpace
        );
        vfs.close(hw).unwrap();

        let ha = vfs
            .open("/", "/tmp/sub/hello", OpenFlags::WriteAppend, None)
            .unwrap();
        assert_eq!(vfs.write(ha, b"!", None), Ok(1));
        vfs.close(ha).unwrap();

        let h_new_append = vfs
            .open("/", "/tmp/sub/brand_new", OpenFlags::WriteAppend, None)
            .unwrap();
        assert_eq!(vfs.write(h_new_append, b"ok", None), Ok(2));
        vfs.close(h_new_append).unwrap();
        assert_eq!(vfs.stat("/", "/tmp/sub/brand_new", None).unwrap().size, 2);
        let mut tmp_sink: ArrayDirSink<8> = ArrayDirSink::new();
        vfs.list("/", "/tmp/sub", None, &mut tmp_sink).unwrap();
        assert_eq!(tmp_sink.len(), 4);

        let hr = vfs
            .open("/", "/tmp/sub/hello", OpenFlags::Read, None)
            .unwrap();
        assert_eq!(vfs.read(hr, &mut buf, None), Ok(6));
        assert_eq!(&buf[..6], b"hello!");
        assert_eq!(vfs.read(hr, &mut [], None), Ok(0));
        vfs.remove("/", "/tmp/sub/hello", None).unwrap();
        assert_eq!(
            vfs.read(hr, &mut buf, None).unwrap_err(),
            VfsError::NotFound
        );
        vfs.close(hr).unwrap();

        vfs.remove("/", "/tmp/sub/brand_new", None).unwrap();

        assert_eq!(
            vfs.open("/", "/tmp/sub/missing_ro", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        vfs.remove("/", "/tmp/sub/h0", None).unwrap();
        vfs.remove("/", "/tmp/sub/h1", None).unwrap();

        // /etc mounted with a second RamFs backend.
        let mut mock_etc = RamFs::new();
        assert_eq!(
            vfs.mkdir("/", "/etc", Some(&mut mock_etc)).unwrap_err(),
            VfsError::AlreadyExists
        );
        assert_eq!(
            vfs.mkdir("/", "/etc", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.mkdir("/", "/", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        vfs.mkdir("/", "/etc/www", Some(&mut mock_etc)).unwrap();
        let he = vfs
            .open(
                "/",
                "/etc/www/a",
                OpenFlags::WriteTruncate,
                Some(&mut mock_etc),
            )
            .unwrap();
        assert_eq!(vfs.write(he, b"ok", Some(&mut mock_etc)), Ok(2));
        vfs.close(he).unwrap();
        assert_eq!(
            vfs.stat("/", "/etc/www/a", Some(&mock_etc)).unwrap().size,
            2
        );
        let mut etc_sink: ArrayDirSink<4> = ArrayDirSink::new();
        vfs.list("/", "/etc/www", Some(&mock_etc), &mut etc_sink)
            .unwrap();
        assert_eq!(etc_sink.len(), 1);
        let her = vfs
            .open("/", "/etc/www/a", OpenFlags::Read, Some(&mut mock_etc))
            .unwrap();
        assert_eq!(vfs.read(her, &mut buf, Some(&mock_etc)), Ok(2));
        assert_eq!(&buf[..2], b"ok");
        assert_eq!(
            vfs.read(her, &mut buf, None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.write(her, b"x", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        vfs.close(her).unwrap();
        let hew = vfs
            .open("/", "/etc/www/a", OpenFlags::ReadWrite, Some(&mut mock_etc))
            .unwrap();
        assert_eq!(vfs.write(hew, b"x", None).unwrap_err(), VfsError::NotFound);
        assert_eq!(
            vfs.open("/", "/etc/www/bad_p", OpenFlags::WriteTruncate, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.open(
                "/",
                "/etc/no_parent/f",
                OpenFlags::WriteTruncate,
                Some(&mut mock_etc)
            )
            .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.write(hew, &[0x99u8; TMP_MAX_BYTES + 1], Some(&mut mock_etc))
                .unwrap_err(),
            VfsError::NoSpace
        );
        let h_etc_dir = vfs
            .open("/", "/etc/www/a", OpenFlags::Read, Some(&mut mock_etc))
            .unwrap();
        mock_etc.remove("www/a").unwrap();
        assert_eq!(
            vfs.read(h_etc_dir, &mut buf, Some(&mock_etc)).unwrap_err(),
            VfsError::NotFound
        );
        vfs.close(h_etc_dir).unwrap();
        vfs.close(hew).unwrap();
        vfs.remove("/", "/etc/www", Some(&mut mock_etc)).unwrap();
        assert_eq!(
            vfs.remove("/", "/etc/x", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.remove("/", "/bin/cat", None).unwrap_err(),
            VfsError::PermissionDenied
        );

        // Exhaust MAX_OPEN_FILES (16).
        let mut open_handles = std::vec::Vec::new();
        for _ in 0..MAX_OPEN_FILES {
            open_handles.push(vfs.open("/", "/bin/ls", OpenFlags::Read, None).unwrap());
        }
        assert_eq!(
            vfs.open("/", "/bin/ls", OpenFlags::Read, None).unwrap_err(),
            VfsError::NoSpace
        );
        for h in open_handles {
            vfs.close(h).unwrap();
        }
    }
}
