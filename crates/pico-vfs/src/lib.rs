#![no_std]
#![cfg_attr(all(test, coverage_nightly), feature(coverage_attribute))]

pub mod devfs;
pub mod etc_flash;
pub mod path;
pub mod ramfs;
pub mod text;
pub mod types;

use core::future::poll_fn;
use core::task::{Context, Poll};

use pico_flashfs::FlashFs;
use pico_hal_traits::{FlashDevice, HalBundle, RebootMode, SysControl};

use devfs::{
    copy_from_offset, list_dev, poll_read_dev, poll_write_dev, resolve_dev, stat_dev, DevRoute,
    StreamCursor,
};
pub use devfs::{DevContext, TickState};
use etc_flash::{list_flashfs, stat_flashfs, DynFlashMut};
pub use etc_flash::{map_flashfs_err, FlashMount};
pub use path::{normalize_path, VfsPath};
pub use ramfs::{RamFs, TMP_BLOCK_SIZE, TMP_MAX_BYTES, TMP_MAX_NODES, TMP_NUM_BLOCKS};
pub use text::{
    parse_bool_01, parse_duration_ms, parse_u16, parse_u32, parse_u64, parse_u8, TextBuf,
};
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
    Dev,
}

#[derive(Clone, Copy)]
struct OpenHandleSlot {
    active: bool,
    mount: HandleMount,
    dev_route: DevRoute,
    rel_path: [u8; MAX_PATH_LEN],
    rel_len: usize,
    flags: OpenFlags,
    offset: usize,
    pending: [u8; 24],
    pending_pos: usize,
    pending_len: usize,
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
    etc_flash: Option<FlashFs>,
    bin_tools: &'static [&'static str],
    handles: [OpenHandleSlot; MAX_OPEN_FILES],
    tick: TickState,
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
            dev_route: DevRoute::DevRoot,
            rel_path: [0; MAX_PATH_LEN],
            rel_len: 0,
            flags: OpenFlags::Read,
            offset: 0,
            pending: [0; 24],
            pending_pos: 0,
            pending_len: 0,
        };
        Self {
            tmp: RamFs::new(),
            etc_flash: None,
            bin_tools,
            handles: [empty_slot; MAX_OPEN_FILES],
            tick: TickState::new(),
        }
    }

    /// Mounts (or formats if unformatted) persistent [`FlashFs`] at `/etc`.
    pub fn mount_etc<F: FlashDevice>(&mut self, flash: &mut F) -> Result<(), VfsError> {
        self.mount_etc_dyn(flash)
    }

    fn mount_etc_dyn(&mut self, flash: &mut dyn FlashDevice) -> Result<(), VfsError> {
        let mut df = DynFlashMut(flash);
        let fs = FlashFs::mount_or_format(&mut df).map_err(map_flashfs_err)?;
        self.etc_flash = Some(fs);
        Ok(())
    }

    /// Returns `(active_sectors, total_sectors)` when `/etc` is backed by [`FlashFs`].
    pub fn etc_sector_usage(&self) -> Option<(usize, usize)> {
        self.etc_flash.as_ref().map(FlashFs::sector_usage)
    }

    /// Closes open `/etc` handles and erases the persistent `/etc` flash volume cleanly.
    pub fn factory_reset_etc<F: FlashDevice>(&mut self, flash: &mut F) -> Result<(), VfsError> {
        self.factory_reset_etc_dyn(flash)
    }

    fn factory_reset_etc_dyn(&mut self, flash: &mut dyn FlashDevice) -> Result<(), VfsError> {
        for slot in &mut self.handles {
            if slot.active && slot.mount == HandleMount::Etc {
                slot.active = false;
                slot.offset = 0;
            }
        }
        if let Some(ref mut ffs) = self.etc_flash {
            let mut df = DynFlashMut(flash);
            ffs.erase_all(&mut df).map_err(map_flashfs_err)?;
        }
        Ok(())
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
                None => match &self.etc_flash {
                    Some(ffs) => stat_flashfs(ffs, rel),
                    None => {
                        if rel.is_empty() {
                            Ok(dir_stat())
                        } else {
                            Err(VfsError::NotFound)
                        }
                    }
                },
            },
            MountRoute::Dev(rel) => stat_dev(rel),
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
                    sink.push(DirEntry::from_static(name, NodeKind::Directory))?;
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
                None => match &self.etc_flash {
                    Some(ffs) => list_flashfs(ffs, rel, sink),
                    None => {
                        if rel.is_empty() {
                            Ok(())
                        } else {
                            Err(VfsError::NotFound)
                        }
                    }
                },
            },
            MountRoute::Dev(rel) => list_dev(rel, sink),
        }
    }

    /// Creates directory `path` inside `/tmp` or `/etc`.
    pub fn mkdir<'m>(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut (dyn MountFs + 'm)>,
    ) -> Result<(), VfsError> {
        self.mkdir_inner(cwd, path, etc, None)
    }

    /// Creates directory `path`, falling back to mounted persistent [`FlashFs`] for `/etc`.
    pub fn mkdir_with_flash<'m, F: FlashDevice>(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: &mut F,
    ) -> Result<(), VfsError> {
        self.mkdir_inner(cwd, path, etc, Some(flash))
    }

    fn mkdir_inner<'m>(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: Option<&mut dyn FlashDevice>,
    ) -> Result<(), VfsError> {
        let norm = normalize_path(cwd, path)?;
        match route_path(norm.as_str())? {
            MountRoute::Tmp(rel) => mkdir_on_mount(&mut self.tmp, rel),
            MountRoute::Etc(rel) => {
                if let Some(fs) = etc {
                    return mkdir_on_mount(fs, rel);
                }
                if let (Some(ffs), Some(fl)) = (&mut self.etc_flash, flash) {
                    let mut fm = FlashMount::new(ffs, fl);
                    return mkdir_on_mount(&mut fm, rel);
                }
                Err(VfsError::PermissionDenied)
            }
            MountRoute::Root | MountRoute::Bin(_) | MountRoute::Dev(_) => {
                Err(VfsError::PermissionDenied)
            }
        }
    }

    /// Removes a file or empty directory under `/tmp` or `/etc`.
    pub fn remove<'m>(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut (dyn MountFs + 'm)>,
    ) -> Result<(), VfsError> {
        self.remove_inner(cwd, path, etc, None)
    }

    /// Removes a file or empty directory, falling back to mounted persistent [`FlashFs`] for `/etc`.
    pub fn remove_with_flash<'m, F: FlashDevice>(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: &mut F,
    ) -> Result<(), VfsError> {
        self.remove_inner(cwd, path, etc, Some(flash))
    }

    fn remove_inner<'m>(
        &mut self,
        cwd: &str,
        path: &str,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: Option<&mut dyn FlashDevice>,
    ) -> Result<(), VfsError> {
        let norm = normalize_path(cwd, path)?;
        match route_path(norm.as_str())? {
            MountRoute::Tmp(rel) => self.tmp.remove(rel),
            MountRoute::Etc(rel) => {
                if let Some(fs) = etc {
                    return fs.remove(rel);
                }
                if let (Some(ffs), Some(fl)) = (&mut self.etc_flash, flash) {
                    let mut fm = FlashMount::new(ffs, fl);
                    return fm.remove(rel);
                }
                Err(VfsError::PermissionDenied)
            }
            MountRoute::Root | MountRoute::Bin(_) | MountRoute::Dev(_) => {
                Err(VfsError::PermissionDenied)
            }
        }
    }

    /// Opens a file or device handle under `/bin`, `/tmp`, `/etc`, or `/dev`.
    pub fn open<'m>(
        &mut self,
        cwd: &str,
        path: &str,
        flags: OpenFlags,
        etc: Option<&mut (dyn MountFs + 'm)>,
    ) -> Result<FileHandle, VfsError> {
        self.open_inner(cwd, path, flags, etc, None)
    }

    /// Opens a file or device handle, falling back to mounted persistent [`FlashFs`] for `/etc`.
    pub fn open_with_flash<'m, F: FlashDevice>(
        &mut self,
        cwd: &str,
        path: &str,
        flags: OpenFlags,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: &mut F,
    ) -> Result<FileHandle, VfsError> {
        self.open_inner(cwd, path, flags, etc, Some(flash))
    }

    fn open_inner<'m>(
        &mut self,
        cwd: &str,
        path: &str,
        flags: OpenFlags,
        etc: Option<&mut (dyn MountFs + 'm)>,
        flash: Option<&mut dyn FlashDevice>,
    ) -> Result<FileHandle, VfsError> {
        let norm = normalize_path(cwd, path)?;
        let (mount, dev_route, rel_str) = match route_path(norm.as_str())? {
            MountRoute::Root => return Err(VfsError::PermissionDenied),
            MountRoute::Bin(rel) => {
                if flags.allows_write() {
                    return Err(VfsError::PermissionDenied);
                }
                let stat = self.stat_bin(rel)?;
                if stat.kind == NodeKind::Directory {
                    return Err(VfsError::IsDirectory);
                }
                (HandleMount::Bin, DevRoute::DevRoot, rel)
            }
            MountRoute::Tmp(rel) => {
                prepare_mount_open(&mut self.tmp, rel, flags)?;
                (HandleMount::Tmp, DevRoute::DevRoot, rel)
            }
            MountRoute::Etc(rel) => {
                if let Some(fs) = etc {
                    prepare_mount_open(fs, rel, flags)?;
                } else if let (Some(ffs), Some(fl)) = (&mut self.etc_flash, flash) {
                    let mut fm = FlashMount::new(ffs, fl);
                    prepare_mount_open(&mut fm, rel, flags)?;
                } else {
                    return Err(VfsError::NotFound);
                }
                (HandleMount::Etc, DevRoute::DevRoot, rel)
            }
            MountRoute::Dev(rel) => {
                let route = resolve_dev(rel)?;
                let stat = devfs::route_stat(route);
                if stat.kind == NodeKind::Directory {
                    return Err(VfsError::IsDirectory);
                }
                if flags.allows_read() && !stat.readable {
                    return Err(VfsError::PermissionDenied);
                }
                if flags.allows_write() && !stat.writable {
                    return Err(VfsError::PermissionDenied);
                }
                (HandleMount::Dev, route, "")
            }
        };

        for (idx, slot) in self.handles.iter_mut().enumerate() {
            if !slot.active {
                slot.active = true;
                slot.mount = mount;
                slot.dev_route = dev_route;
                slot.rel_len = rel_str.len();
                for (dst, &src) in slot.rel_path.iter_mut().zip(rel_str.as_bytes().iter()) {
                    *dst = src;
                }
                slot.flags = flags;
                slot.offset = 0;
                slot.pending_pos = 0;
                slot.pending_len = 0;
                return Ok(FileHandle(idx as u8));
            }
        }
        Err(VfsError::NoSpace)
    }

    /// Polls a non-blocking or async read from an open file or device handle.
    pub fn poll_read<H: HalBundle>(
        &mut self,
        handle: FileHandle,
        dst: &mut [u8],
        etc: Option<&dyn MountFs>,
        dev: &mut DevContext<'_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, VfsError>> {
        let mut slot = match self.get_handle(handle) {
            Ok(s) => s,
            Err(e) => return Poll::Ready(Err(e)),
        };
        if !slot.flags.allows_read() {
            return Poll::Ready(Err(VfsError::PermissionDenied));
        }

        if slot.mount == HandleMount::Dev {
            let mut offset = slot.offset;
            let cursor = StreamCursor {
                pending: &mut slot.pending,
                pending_pos: &mut slot.pending_pos,
                pending_len: &mut slot.pending_len,
            };
            let poll = poll_read_dev(
                slot.dev_route,
                &mut offset,
                cursor,
                dst,
                dev,
                self.etc_sector_usage(),
                &mut self.tick,
                cx,
            );
            slot.offset = offset;
            self.write_back_slot(handle, slot);
            return poll;
        }

        let rel = slot.rel_str();
        let read_len = match slot.mount {
            HandleMount::Bin => copy_from_offset(rel.as_bytes(), slot.offset, dst),
            HandleMount::Tmp => match self.tmp.read_at(rel, slot.offset, dst) {
                Ok(n) => n,
                Err(e) => return Poll::Ready(Err(e)),
            },
            _ => {
                if let Some(fs) = etc {
                    match fs.read_at(rel, slot.offset, dst) {
                        Ok(n) => n,
                        Err(e) => return Poll::Ready(Err(e)),
                    }
                } else if let Some(ref ffs) = self.etc_flash {
                    let df = DynFlashMut(dev.hal.flash_mut());
                    match ffs.read_at(&df, rel, slot.offset, dst) {
                        Ok(n) => n,
                        Err(e) => return Poll::Ready(Err(map_flashfs_err(e))),
                    }
                } else {
                    return Poll::Ready(Err(VfsError::NotFound));
                }
            }
        };
        self.advance_handle_offset(handle, read_len);
        Poll::Ready(Ok(read_len))
    }

    /// Asynchronously reads bytes from an open file or device handle.
    pub async fn read_async<H: HalBundle>(
        &mut self,
        handle: FileHandle,
        dst: &mut [u8],
        etc: Option<&dyn MountFs>,
        dev: &mut DevContext<'_, H>,
    ) -> Result<usize, VfsError> {
        poll_fn(|cx| self.poll_read(handle, dst, etc, dev, cx)).await
    }

    /// Polls a non-blocking or async write to an open file or device handle.
    pub fn poll_write<'m, H: HalBundle>(
        &mut self,
        handle: FileHandle,
        src: &[u8],
        etc: Option<&mut (dyn MountFs + 'm)>,
        dev: &mut DevContext<'_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<usize, VfsError>> {
        let slot = match self.get_handle(handle) {
            Ok(s) => s,
            Err(e) => return Poll::Ready(Err(e)),
        };
        if !slot.flags.allows_write() {
            return Poll::Ready(Err(VfsError::PermissionDenied));
        }
        if slot.mount == HandleMount::Dev {
            if slot.dev_route == DevRoute::SysReboot {
                let Ok(text) = core::str::from_utf8(src) else {
                    return Poll::Ready(Err(VfsError::InvalidInput));
                };
                let mode = match RebootMode::parse(text) {
                    Ok(m) => m,
                    Err(e) => return Poll::Ready(Err(VfsError::from(e))),
                };
                if mode == RebootMode::FactoryReset {
                    if let Err(e) = self.factory_reset_etc(dev.hal.flash_mut()) {
                        return Poll::Ready(Err(e));
                    }
                    return Poll::Ready(
                        dev.hal
                            .sys_mut()
                            .factory_reset()
                            .map(|()| src.len())
                            .map_err(VfsError::from),
                    );
                }
                return Poll::Ready(
                    dev.hal
                        .sys_mut()
                        .request_reboot(mode)
                        .map(|()| src.len())
                        .map_err(VfsError::from),
                );
            }
            return poll_write_dev(slot.dev_route, src, dev, &mut self.tick, cx);
        }

        let is_append = slot.flags == OpenFlags::WriteAppend;
        let rel = slot.rel_str();
        let res = if slot.mount == HandleMount::Etc {
            if let Some(fs) = etc {
                fs.write_at(rel, slot.offset, src, false, is_append)
            } else if let Some(ref mut ffs) = self.etc_flash {
                let mut df = DynFlashMut(dev.hal.flash_mut());
                ffs.write_at(&mut df, rel, slot.offset, src, false, is_append)
                    .map_err(map_flashfs_err)
            } else {
                Err(VfsError::NotFound)
            }
        } else {
            self.tmp.write_at(rel, slot.offset, src, false, is_append)
        };
        let written = match res {
            Ok(n) => n,
            Err(e) => return Poll::Ready(Err(e)),
        };
        self.advance_handle_offset(handle, written);
        Poll::Ready(Ok(written))
    }

    /// Asynchronously writes bytes to an open file or device handle.
    pub async fn write_async<'m, H: HalBundle>(
        &mut self,
        handle: FileHandle,
        src: &[u8],
        mut etc: Option<&mut (dyn MountFs + 'm)>,
        dev: &mut DevContext<'_, H>,
    ) -> Result<usize, VfsError> {
        poll_fn(|cx| self.poll_write(handle, src, etc.as_deref_mut(), dev, cx)).await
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

    fn write_back_slot(&mut self, handle: FileHandle, updated: OpenHandleSlot) {
        let target = handle.slot_index();
        for (idx, slot) in self.handles.iter_mut().enumerate() {
            if idx == target {
                *slot = updated;
            }
        }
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

fn mkdir_on_mount(fs: &mut dyn MountFs, rel: &str) -> Result<(), VfsError> {
    if rel.is_empty() {
        return Err(VfsError::AlreadyExists);
    }
    fs.mkdir(rel)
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
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use core::pin::pin;
    use core::task::Waker;
    use std::collections::VecDeque;
    use std::vec::Vec;

    use pico_exec::{Executor, TimerQueue};
    use pico_hal_traits::{
        AdcBank, AdcChannel, Clock, ConsoleIo, EntropySource, FlashDevice, GpioBank, GpioEdge,
        GpioLevel, GpioMode, GpioPin, HalError, MemStats, NetControl, PwmBank, RebootMode,
        SysControl, WifiCommand, WifiState,
    };

    use super::*;

    struct MockClock {
        now_us: u64,
        wall: Option<u64>,
    }

    impl Clock for MockClock {
        fn now_us(&self) -> u64 {
            self.now_us
        }

        fn wall_epoch_secs(&self) -> Option<u64> {
            self.wall
        }

        fn set_wall_epoch_secs(&mut self, epoch_secs: u64) {
            self.wall = Some(epoch_secs);
        }
    }

    struct MockGpio {
        modes: [GpioMode; 32],
        levels: [GpioLevel; 32],
        wl_led: GpioLevel,
        edges: VecDeque<Result<GpioEdge, HalError>>,
        edge_waker: Option<Waker>,
        fail_next: bool,
    }

    impl MockGpio {
        fn new() -> Self {
            Self {
                modes: [GpioMode::Input; 32],
                levels: [GpioLevel::Low; 32],
                wl_led: GpioLevel::Low,
                edges: VecDeque::new(),
                edge_waker: None,
                fail_next: false,
            }
        }

        fn push_edge(&mut self, ev: Result<GpioEdge, HalError>) {
            self.edges.push_back(ev);
            if let Some(w) = self.edge_waker.take() {
                w.wake();
            }
        }
    }

    impl GpioBank for MockGpio {
        fn set_mode(&mut self, pin: GpioPin, mode: GpioMode) -> Result<(), HalError> {
            if self.fail_next {
                self.fail_next = false;
                return Err(HalError::IoError);
            }
            match pin {
                GpioPin::User(p) => self.modes[usize::from(p)] = mode,
                GpioPin::WlLed => return Err(HalError::NotSupported),
            }
            Ok(())
        }

        fn mode(&self, pin: GpioPin) -> Result<GpioMode, HalError> {
            if self.fail_next {
                return Err(HalError::IoError);
            }
            match pin {
                GpioPin::User(p) => Ok(self.modes[usize::from(p)]),
                GpioPin::WlLed => Ok(GpioMode::Output),
            }
        }

        fn write(&mut self, pin: GpioPin, level: GpioLevel) -> Result<(), HalError> {
            if self.fail_next {
                self.fail_next = false;
                return Err(HalError::IoError);
            }
            match pin {
                GpioPin::User(p) => self.levels[usize::from(p)] = level,
                GpioPin::WlLed => self.wl_led = level,
            }
            Ok(())
        }

        fn read(&self, pin: GpioPin) -> Result<GpioLevel, HalError> {
            if self.fail_next {
                return Err(HalError::IoError);
            }
            match pin {
                GpioPin::User(p) => Ok(self.levels[usize::from(p)]),
                GpioPin::WlLed => Ok(self.wl_led),
            }
        }

        fn poll_edge(
            &mut self,
            _pin: GpioPin,
            cx: &mut Context<'_>,
        ) -> Poll<Result<GpioEdge, HalError>> {
            if let Some(ev) = self.edges.pop_front() {
                Poll::Ready(ev)
            } else {
                self.edge_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    struct MockPwm {
        freq: [u32; 8],
        duty: [u16; 8],
        enabled: [bool; 8],
        fail: bool,
    }

    impl MockPwm {
        fn new() -> Self {
            Self {
                freq: [1000; 8],
                duty: [0; 8],
                enabled: [false; 8],
                fail: false,
            }
        }
    }

    impl PwmBank for MockPwm {
        fn set_freq_hz(&mut self, channel: u8, freq_hz: u32) -> Result<(), HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            self.freq[usize::from(channel)] = freq_hz;
            Ok(())
        }

        fn freq_hz(&self, channel: u8) -> Result<u32, HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            Ok(self.freq[usize::from(channel)])
        }

        fn set_duty(&mut self, channel: u8, duty: u16) -> Result<(), HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            self.duty[usize::from(channel)] = duty;
            Ok(())
        }

        fn duty(&self, channel: u8) -> Result<u16, HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            Ok(self.duty[usize::from(channel)])
        }

        fn set_enabled(&mut self, channel: u8, enabled: bool) -> Result<(), HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            self.enabled[usize::from(channel)] = enabled;
            Ok(())
        }

        fn is_enabled(&self, channel: u8) -> Result<bool, HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            Ok(self.enabled[usize::from(channel)])
        }
    }

    struct MockAdc {
        mv: [u16; 3],
        temp: i16,
        fail: bool,
    }

    impl AdcBank for MockAdc {
        fn read_millivolts(&mut self, channel: AdcChannel) -> Result<u16, HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            let idx = match channel {
                AdcChannel::Ch0 => 0,
                AdcChannel::Ch1 => 1,
                AdcChannel::Ch2 => 2,
            };
            Ok(self.mv[idx])
        }

        fn read_die_temp_deci_c(&mut self) -> Result<i16, HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            Ok(self.temp)
        }
    }

    struct MockFlash {
        data: Vec<u8>,
        fail_erase: bool,
        fail_program: bool,
    }
    impl MockFlash {
        fn empty() -> Self {
            Self {
                data: Vec::new(),
                fail_erase: false,
                fail_program: false,
            }
        }
        fn with_sectors(sectors: usize) -> Self {
            Self {
                data: std::vec![pico_hal_traits::FLASH_ERASED_BYTE; sectors * pico_hal_traits::FLASH_SECTOR_SIZE],
                fail_erase: false,
                fail_program: false,
            }
        }
    }
    impl FlashDevice for MockFlash {
        fn total_size(&self) -> usize {
            self.data.len()
        }
        fn read(&self, offset: usize, buf: &mut [u8]) -> Result<(), HalError> {
            pico_hal_traits::validate_flash_read(offset, buf.len(), self.data.len())?;
            buf.copy_from_slice(&self.data[offset..offset + buf.len()]);
            Ok(())
        }
        fn program_page(&mut self, offset: usize, data: &[u8]) -> Result<(), HalError> {
            if self.fail_program {
                return Err(HalError::IoError);
            }
            pico_hal_traits::validate_flash_program(offset, data.len(), self.data.len())?;
            for (d, &s) in self.data[offset..offset + data.len()]
                .iter_mut()
                .zip(data.iter())
            {
                *d &= s;
            }
            Ok(())
        }
        fn erase_sector(&mut self, offset: usize) -> Result<(), HalError> {
            if self.fail_erase {
                return Err(HalError::IoError);
            }
            pico_hal_traits::validate_flash_erase(offset, self.data.len())?;
            self.data[offset..offset + pico_hal_traits::FLASH_SECTOR_SIZE]
                .fill(pico_hal_traits::FLASH_ERASED_BYTE);
            Ok(())
        }
    }

    struct MockConsole {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
    }

    impl MockConsole {
        fn new() -> Self {
            Self {
                rx: VecDeque::new(),
                tx: Vec::new(),
            }
        }
    }

    impl ConsoleIo for MockConsole {
        fn poll_read(
            &mut self,
            buf: &mut [u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            if self.rx.is_empty() {
                return Poll::Pending;
            }
            let mut n = 0;
            while n < buf.len() {
                if let Some(b) = self.rx.pop_front() {
                    buf[n] = b;
                    n += 1;
                } else {
                    break;
                }
            }
            Poll::Ready(Ok(n))
        }

        fn poll_write(
            &mut self,
            data: &[u8],
            _cx: &mut Context<'_>,
        ) -> Poll<Result<usize, HalError>> {
            self.tx.extend_from_slice(data);
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), HalError>> {
            Poll::Ready(Ok(()))
        }
    }

    struct MockEntropy;
    impl EntropySource for MockEntropy {
        fn fill_bytes(&mut self, out: &mut [u8]) -> Result<(), HalError> {
            out.fill(0xAA);
            Ok(())
        }
    }

    struct MockSys {
        stats: MemStats,
        last_reboot: Option<RebootMode>,
        fail_reboot: bool,
    }

    impl SysControl for MockSys {
        fn request_reboot(&mut self, mode: RebootMode) -> Result<(), HalError> {
            if self.fail_reboot {
                return Err(HalError::Busy);
            }
            self.last_reboot = Some(mode);
            Ok(())
        }
        fn feed_watchdog(&mut self) {}
        fn mem_stats(&self) -> MemStats {
            self.stats
        }
    }

    struct MockNet {
        state: WifiState,
        scan_text: &'static str,
        last_cmd: Option<WifiCommand>,
        fail: bool,
    }

    impl NetControl for MockNet {
        fn wifi_state(&self) -> WifiState {
            self.state
        }
        fn write_scan_report(&mut self, out: &mut [u8]) -> Result<usize, HalError> {
            if self.fail {
                return Err(HalError::IoError);
            }
            let n = copy_from_offset(self.scan_text.as_bytes(), 0, out);
            Ok(n)
        }
        fn wifi_ctl(&mut self, cmd: WifiCommand) -> Result<(), HalError> {
            if self.fail {
                return Err(HalError::Busy);
            }
            self.last_cmd = Some(cmd);
            Ok(())
        }
    }

    struct MockHal {
        clock: MockClock,
        gpio: MockGpio,
        pwm: MockPwm,
        adc: MockAdc,
        flash: MockFlash,
        console: MockConsole,
        entropy: MockEntropy,
        sys: MockSys,
        net: MockNet,
    }

    impl MockHal {
        fn new() -> Self {
            Self {
                clock: MockClock {
                    now_us: 12_500,
                    wall: None,
                },
                gpio: MockGpio::new(),
                pwm: MockPwm::new(),
                adc: MockAdc {
                    mv: [1100, 2200, 3300],
                    temp: 243,
                    fail: false,
                },
                flash: MockFlash::empty(),
                console: MockConsole::new(),
                entropy: MockEntropy,
                sys: MockSys {
                    stats: MemStats {
                        tasks_used: 2,
                        tasks_cap: 32,
                        pipes_used: 1,
                        pipes_cap: 8,
                        tmp_bytes_used: 256,
                        tmp_bytes_cap: 16384,
                        flash_sectors_used: 4,
                        flash_sectors_cap: 256,
                    },
                    last_reboot: None,
                    fail_reboot: false,
                },
                net: MockNet {
                    state: WifiState::Down,
                    scan_text: "-54 WPA2 HomeNet\n",
                    last_cmd: None,
                    fail: false,
                },
            }
        }
    }

    impl HalBundle for MockHal {
        type Clock = MockClock;
        type Gpio = MockGpio;
        type Pwm = MockPwm;
        type Adc = MockAdc;
        type Flash = MockFlash;
        type Console = MockConsole;
        type Entropy = MockEntropy;
        type Sys = MockSys;
        type Net = MockNet;

        fn clock(&self) -> &Self::Clock {
            &self.clock
        }
        fn clock_mut(&mut self) -> &mut Self::Clock {
            &mut self.clock
        }
        fn gpio(&self) -> &Self::Gpio {
            &self.gpio
        }
        fn gpio_mut(&mut self) -> &mut Self::Gpio {
            &mut self.gpio
        }
        fn pwm(&self) -> &Self::Pwm {
            &self.pwm
        }
        fn pwm_mut(&mut self) -> &mut Self::Pwm {
            &mut self.pwm
        }
        fn adc_mut(&mut self) -> &mut Self::Adc {
            &mut self.adc
        }
        fn flash(&self) -> &Self::Flash {
            &self.flash
        }
        fn flash_mut(&mut self) -> &mut Self::Flash {
            &mut self.flash
        }
        fn console_mut(&mut self) -> &mut Self::Console {
            &mut self.console
        }
        fn entropy_mut(&mut self) -> &mut Self::Entropy {
            &mut self.entropy
        }
        fn sys(&self) -> &Self::Sys {
            &self.sys
        }
        fn sys_mut(&mut self) -> &mut Self::Sys {
            &mut self.sys
        }
        fn net(&self) -> &Self::Net {
            &self.net
        }
        fn net_mut(&mut self) -> &mut Self::Net {
            &mut self.net
        }
    }

    fn read_to_string(
        vfs: &mut Vfs,
        path: &str,
        etc: Option<&dyn MountFs>,
        dev: &mut DevContext<'_, MockHal>,
    ) -> std::string::String {
        let h = vfs.open("/", path, OpenFlags::Read, None).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let Poll::Ready(res) = vfs.poll_read(
                h,
                &mut buf,
                etc,
                dev,
                &mut Context::from_waker(Waker::noop()),
            ) else {
                panic!("unexpected Pending on sync read {path}");
            };
            let n = res.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        vfs.close(h).unwrap();
        std::string::String::from_utf8(out).unwrap()
    }

    fn write_all_dev(
        vfs: &mut Vfs,
        path: &str,
        data: &[u8],
        dev: &mut DevContext<'_, MockHal>,
    ) -> Result<usize, VfsError> {
        let h = vfs.open("/", path, OpenFlags::WriteTruncate, None)?;
        let res = match vfs.poll_write(h, data, None, dev, &mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(r) => r,
            Poll::Pending => Err(VfsError::Busy),
        };
        vfs.close(h)?;
        res
    }

    #[test]
    fn text_buf_and_parsers_cover_all_branches() {
        let mut tb: TextBuf<16> = TextBuf::default();
        assert_eq!(tb.as_str(), "");
        tb.push_u64(0).unwrap();
        assert_eq!(tb.as_str(), "0");
        let mut tb2: TextBuf<16> = TextBuf::new();
        tb2.push_i32(-42).unwrap();
        tb2.push_byte(b',').unwrap();
        tb2.push_i32(7).unwrap();
        assert_eq!(tb2.as_str(), "-42,7");
        let mut tb3: TextBuf<32> = TextBuf::new();
        tb3.push_ipv4([192, 168, 4, 1]).unwrap();
        tb3.push_byte(b' ').unwrap();
        tb3.push_deci_c(-52).unwrap();
        tb3.push_byte(b' ').unwrap();
        tb3.push_deci_c(243).unwrap();
        assert_eq!(tb3.as_str(), "192.168.4.1 -5.2 24.3");

        // Overflow checks on every push helper.
        let mut tiny0: TextBuf<0> = TextBuf::new();
        assert_eq!(tiny0.push_byte(b'a'), Err(VfsError::NoSpace));
        assert_eq!(tiny0.push_str("a"), Err(VfsError::NoSpace));
        assert_eq!(tiny0.push_u64(12), Err(VfsError::NoSpace));
        assert_eq!(tiny0.push_i32(-1), Err(VfsError::NoSpace));
        assert_eq!(tiny0.push_ipv4([1, 2, 3, 4]), Err(VfsError::NoSpace));
        assert_eq!(tiny0.push_deci_c(-5), Err(VfsError::NoSpace));
        let mut tiny2: TextBuf<2> = TextBuf::new();
        assert_eq!(tiny2.push_ipv4([1, 2, 3, 4]), Err(VfsError::NoSpace));
        let mut tiny3: TextBuf<3> = TextBuf::new();
        assert_eq!(tiny3.push_ipv4([192, 168, 4, 1]), Err(VfsError::NoSpace));
        let mut tiny4: TextBuf<4> = TextBuf::new();
        assert_eq!(tiny4.push_ipv4([192, 168, 4, 1]), Err(VfsError::NoSpace));
        let mut tiny1: TextBuf<1> = TextBuf::new();
        assert_eq!(tiny1.push_i32(-12), Err(VfsError::NoSpace));
        assert_eq!(tiny1.push_deci_c(12), Err(VfsError::NoSpace));
        let mut tiny2_deci: TextBuf<2> = TextBuf::new();
        assert_eq!(tiny2_deci.push_deci_c(12), Err(VfsError::NoSpace));
        let mut tiny2_dot: TextBuf<2> = TextBuf::new();
        assert_eq!(tiny2_dot.push_deci_c(120), Err(VfsError::NoSpace));

        assert_eq!(parse_u64(" 42\n"), Ok(42));
        assert_eq!(parse_u64(""), Err(VfsError::InvalidInput));
        assert_eq!(parse_u64("abc"), Err(VfsError::InvalidInput));
        assert_eq!(parse_u32("70000"), Ok(70000));
        assert_eq!(parse_u32(""), Err(VfsError::InvalidInput));
        assert_eq!(parse_u32("9999999999999"), Err(VfsError::InvalidInput));
        assert_eq!(parse_u16("1000"), Ok(1000));
        assert_eq!(parse_u16(""), Err(VfsError::InvalidInput));
        assert_eq!(parse_u16("70000"), Err(VfsError::InvalidInput));
        assert_eq!(parse_u8("28"), Ok(28));
        assert_eq!(parse_u8(""), Err(VfsError::InvalidInput));
        assert_eq!(parse_u8("300"), Err(VfsError::InvalidInput));
        assert_eq!(parse_bool_01("0\n"), Ok(false));
        assert_eq!(parse_bool_01("1"), Ok(true));
        assert_eq!(parse_bool_01("2"), Err(VfsError::InvalidInput));
        assert_eq!(parse_duration_ms("500ms\n"), Ok(500));
        assert_eq!(parse_duration_ms("250"), Ok(250));
        assert_eq!(parse_duration_ms("0ms"), Err(VfsError::InvalidInput));
        assert_eq!(parse_duration_ms("bad"), Err(VfsError::InvalidInput));
    }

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
    fn path_and_dir_sink_cover_edge_cases() {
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
    fn ramfs_and_vfs_mount_routing() {
        let mut fs = RamFs::default();
        assert_eq!(fs.stat("").unwrap().kind, NodeKind::Directory);
        assert_eq!(fs.stat("missing").unwrap_err(), VfsError::NotFound);
        assert_eq!(fs.mkdir("a/b").unwrap_err(), VfsError::NotFound);
        fs.mkdir("a").unwrap();
        assert_eq!(fs.mkdir("a").unwrap_err(), VfsError::AlreadyExists);
        assert_eq!(fs.mkdir("").unwrap_err(), VfsError::AlreadyExists);
        fs.mkdir("a/b").unwrap();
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

        let big = [0x42u8; 600];
        assert_eq!(fs.write_at("a/b/big", 0, &big, true, false), Ok(600));
        assert_eq!(fs.mkdir("a/b/big/sub").unwrap_err(), VfsError::NotDirectory);
        let mut sink: ArrayDirSink<8> = ArrayDirSink::new();
        fs.list("a/b", &mut sink).unwrap();
        let mut root_sink: ArrayDirSink<8> = ArrayDirSink::new();
        fs.list("", &mut root_sink).unwrap();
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
        let seg33 = "n".repeat(MAX_NAME_LEN + 1);
        fs.write_at(&seg33, 0, b"1", true, false).unwrap();
        assert_eq!(fs.list("", &mut sink).unwrap_err(), VfsError::InvalidInput);
        fs.remove(&seg33).unwrap();

        assert_eq!(fs.write_at("a/b/big", 0, b"TAIL", false, true), Ok(4));
        assert_eq!(fs.write_at("a/b/big", 610, b"END", false, false), Ok(3));
        let mut out = [0u8; 700];
        assert_eq!(fs.read_at("a/b/big", 613, &mut out), Ok(0));
        assert_eq!(fs.read_at("a/b/big", 0, &mut []), Ok(0));
        assert_eq!(fs.read_at("a/b/big", 0, &mut out), Ok(613));
        assert_eq!(
            fs.write_at("a/b/big", usize::MAX, b"x", false, false)
                .unwrap_err(),
            VfsError::NoSpace
        );
        assert_eq!(fs.write_at("a/b/big", 0, b"hi", true, false), Ok(2));
        let too_big = [0x11u8; TMP_MAX_BYTES + 1];
        assert_eq!(
            fs.write_at("a/b/big", 0, &too_big, true, false)
                .unwrap_err(),
            VfsError::NoSpace
        );
        assert_eq!(fs.remove("").unwrap_err(), VfsError::PermissionDenied);
        assert_eq!(fs.remove("missing").unwrap_err(), VfsError::NotFound);
        assert_eq!(fs.remove("a/b").unwrap_err(), VfsError::NotEmpty);
        fs.remove("a/b/big").unwrap();
        fs.remove("a/b").unwrap();
        fs.remove("a").unwrap();
        for i in 0..TMP_MAX_NODES {
            let name = std::format!("f{i}");
            fs.write_at(&name, 0, b"x", true, false).unwrap();
        }
        assert_eq!(
            fs.write_at("overflow", 0, b"x", true, false).unwrap_err(),
            VfsError::NoSpace
        );
        for i in 0..TMP_MAX_NODES {
            let name = std::format!("f{i}");
            fs.remove(&name).unwrap();
        }
        for i in 0..TMP_MAX_NODES {
            let name = std::format!("d{i}");
            fs.mkdir(&name).unwrap();
        }
        assert_eq!(fs.mkdir("d_overflow").unwrap_err(), VfsError::NoSpace);

        // Vfs handle & mount integration.
        static TOOLS: &[&str] = &["ls", "cat"];
        let mut vfs = Vfs::new(TOOLS);
        let _d = Vfs::default();
        assert_eq!(vfs.tmp_usage(), (0, TMP_MAX_BYTES));

        let mut hal = MockHal::new();
        let timers = TimerQueue::new();
        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "1 cat\n",
        };
        let cx = &mut Context::from_waker(Waker::noop());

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

        let mut rsink: ArrayDirSink<8> = ArrayDirSink::new();
        vfs.list("/", "/", None, &mut rsink).unwrap();
        assert_eq!(rsink.len(), 4);
        assert_eq!(
            vfs.list("/", "", None, &mut rsink).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.list("/", "/unknown", None, &mut rsink).unwrap_err(),
            VfsError::NotFound
        );
        let mut tiny_root: ArrayDirSink<1> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/", None, &mut tiny_root).unwrap_err(),
            VfsError::NoSpace
        );
        let mut bsink: ArrayDirSink<8> = ArrayDirSink::new();
        vfs.list("/", "/bin", None, &mut bsink).unwrap();
        let mut tbsink: ArrayDirSink<1> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/bin", None, &mut tbsink).unwrap_err(),
            VfsError::NoSpace
        );
        static BAD_TOOLS: &[&str] = &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"];
        assert_eq!(
            Vfs::new(BAD_TOOLS)
                .list("/", "/bin", None, &mut bsink)
                .unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.list("/", "/bin/cat", None, &mut bsink).unwrap_err(),
            VfsError::NotDirectory
        );
        assert_eq!(
            vfs.list("/", "/bin/nope", None, &mut bsink).unwrap_err(),
            VfsError::NotFound
        );
        let mut esink: ArrayDirSink<4> = ArrayDirSink::new();
        vfs.list("/", "/etc", None, &mut esink).unwrap();
        assert_eq!(
            vfs.list("/", "/etc/x", None, &mut esink).unwrap_err(),
            VfsError::NotFound
        );

        assert_eq!(
            vfs.mkdir("/", "", None).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.mkdir("/", "/unknown", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.mkdir("/", "/tmp", None).unwrap_err(),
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
        assert_eq!(
            vfs.remove("/", "", None).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            vfs.remove("/", "/unknown", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.remove("/", "/etc/x", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.remove("/", "/bin/cat", None).unwrap_err(),
            VfsError::PermissionDenied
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
            vfs.open("/", "/dev/unknown", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.open("/", "/", OpenFlags::Read, None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.open("/", "/bin", OpenFlags::Read, None).unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            vfs.open("/", "/bin/nope", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.open("/", "/bin/cat", OpenFlags::WriteTruncate, None)
                .unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.open("/", "/tmp", OpenFlags::Read, None).unwrap_err(),
            VfsError::IsDirectory
        );
        vfs.mkdir("/", "/tmp/sub", None).unwrap();
        assert_eq!(
            vfs.stat("/", "/tmp/sub", None).unwrap().kind,
            NodeKind::Directory
        );
        vfs.list("/", "/tmp", None, &mut rsink).unwrap();
        assert_eq!(
            vfs.open("/", "/tmp/sub", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            vfs.open("/", "/tmp/sub", OpenFlags::WriteAppend, None)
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
        assert_eq!(
            vfs.open("/", "/tmp/sub/missing", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::NotFound
        );

        let hb = vfs.open("/", "/bin/cat", OpenFlags::Read, None).unwrap();
        let mut rbuf = [0u8; 16];
        assert_eq!(
            vfs.poll_read(hb, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Ok(3))
        );
        assert_eq!(&rbuf[..3], b"cat");
        assert_eq!(
            vfs.poll_read(hb, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Ok(0))
        );
        assert_eq!(
            vfs.poll_write(hb, b"x", None, &mut dev, cx),
            Poll::Ready(Err(VfsError::PermissionDenied))
        );
        vfs.close(hb).unwrap();
        assert_eq!(vfs.close(hb).unwrap_err(), VfsError::NotFound);

        let h0 = vfs
            .open("/", "/tmp/sub/a", OpenFlags::WriteTruncate, None)
            .unwrap();
        let h1 = vfs
            .open("/", "/tmp/sub/b", OpenFlags::WriteAppend, None)
            .unwrap();
        vfs.close(h1).unwrap();
        let h1_reopen = vfs
            .open("/", "/tmp/sub/b", OpenFlags::WriteAppend, None)
            .unwrap();
        assert_eq!(
            vfs.poll_write(h1_reopen, b"!", None, &mut dev, cx),
            Poll::Ready(Ok(1))
        );
        vfs.close(h1_reopen).unwrap();
        assert_eq!(
            vfs.poll_read(h1, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        assert_eq!(
            vfs.poll_write(h1, b"x", None, &mut dev, cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        assert_eq!(
            vfs.poll_read(h0, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Err(VfsError::PermissionDenied))
        );
        assert_eq!(
            vfs.poll_write(h0, b"hi", None, &mut dev, cx),
            Poll::Ready(Ok(2))
        );
        assert_eq!(
            vfs.poll_write(h0, &[0u8; TMP_MAX_BYTES + 1], None, &mut dev, cx),
            Poll::Ready(Err(VfsError::NoSpace))
        );
        vfs.close(h0).unwrap();

        let h0r = vfs.open("/", "/tmp/sub/a", OpenFlags::Read, None).unwrap();
        assert_eq!(
            vfs.poll_read(h0r, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Ok(2))
        );
        vfs.remove("/", "/tmp/sub/a", None).unwrap();
        assert_eq!(
            vfs.poll_read(h0r, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        vfs.close(h0r).unwrap();

        // /etc mount integration.
        let mut mock_etc = RamFs::new();
        assert_eq!(
            vfs.mkdir("/", "/etc", Some(&mut mock_etc)).unwrap_err(),
            VfsError::AlreadyExists
        );
        assert_eq!(
            vfs.open("/", "/etc/x", OpenFlags::Read, None).unwrap_err(),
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
            vfs.open(
                "/",
                "/etc/no_parent/f",
                OpenFlags::ReadWrite,
                Some(&mut mock_etc)
            )
            .unwrap_err(),
            VfsError::NotFound
        );
        vfs.mkdir("/", "/etc/d", Some(&mut mock_etc)).unwrap();
        let he = vfs
            .open(
                "/",
                "/etc/d/f",
                OpenFlags::WriteTruncate,
                Some(&mut mock_etc),
            )
            .unwrap();
        assert_eq!(
            vfs.poll_write(he, b"ab", Some(&mut mock_etc), &mut dev, cx),
            Poll::Ready(Ok(2))
        );
        assert_eq!(
            vfs.poll_write(he, b"x", None, &mut dev, cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        vfs.close(he).unwrap();
        assert_eq!(vfs.stat("/", "/etc/d/f", Some(&mock_etc)).unwrap().size, 2);
        let mut es2: ArrayDirSink<4> = ArrayDirSink::new();
        vfs.list("/", "/etc/d", Some(&mock_etc), &mut es2).unwrap();
        let her = vfs
            .open("/", "/etc/d/f", OpenFlags::Read, Some(&mut mock_etc))
            .unwrap();
        assert_eq!(
            vfs.poll_read(her, &mut rbuf, Some(&mock_etc), &mut dev, cx),
            Poll::Ready(Ok(2))
        );
        assert_eq!(
            vfs.poll_read(her, &mut rbuf, None, &mut dev, cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        mock_etc.remove("d/f").unwrap();
        assert_eq!(
            vfs.poll_read(her, &mut rbuf, Some(&mock_etc), &mut dev, cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        vfs.close(her).unwrap();
        vfs.remove("/", "/etc/d", Some(&mut mock_etc)).unwrap();

        // Exhaust MAX_OPEN_FILES.
        let mut all = Vec::new();
        for _ in 0..MAX_OPEN_FILES {
            all.push(vfs.open("/", "/bin/ls", OpenFlags::Read, None).unwrap());
        }
        assert_eq!(
            vfs.open("/", "/bin/ls", OpenFlags::Read, None).unwrap_err(),
            VfsError::NoSpace
        );
        for h in all {
            vfs.close(h).unwrap();
        }
    }

    #[test]
    fn devfs_listings_stat_sync_nodes_and_errors() {
        assert_eq!(TickState::default().period_ms, 1_000);
        let mut vfs = Vfs::new(&[]);
        let mut hal = MockHal::new();
        let timers = TimerQueue::new();
        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "1 watch 500 cat /dev/adc/temp\n",
        };

        // Directory listings across the /dev tree.
        let dir_cases = [
            ("/dev", 7usize),
            ("/dev/gpio", 27),
            ("/dev/gpio/22", 3),
            ("/dev/gpio/wl0", 1),
            ("/dev/pwm", 8),
            ("/dev/pwm/0", 3),
            ("/dev/adc", 4),
            ("/dev/time", 3),
            ("/dev/net", 1),
            ("/dev/net/wifi", 3),
            ("/dev/console", 3),
            ("/dev/sys", 3),
        ];
        for (path, expected) in dir_cases {
            assert_eq!(vfs.stat("/", path, None).unwrap().kind, NodeKind::Directory);
            let mut sink: ArrayDirSink<32> = ArrayDirSink::new();
            vfs.list("/", path, None, &mut sink).unwrap();
            assert_eq!(sink.len(), expected, "mismatch for {path}");
        }

        // Invalid paths, overflow sinks, non-dir list, open permission errors.
        assert_eq!(
            vfs.stat("/", "/dev/gpio/23", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/gpio/bad", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/gpio/29", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/gpio/22/bad", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/gpio/22/val/extra", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/pwm/8", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/pwm/bad", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/pwm/0/bad", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/adc/3", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/adc/bad", None).unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.stat("/", "/dev/bogus", None).unwrap_err(),
            VfsError::NotFound
        );
        let mut bogus_sink: ArrayDirSink<4> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/dev/bogus", None, &mut bogus_sink)
                .unwrap_err(),
            VfsError::NotFound
        );

        let mut tiny: ArrayDirSink<0> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/dev/gpio", None, &mut tiny).unwrap_err(),
            VfsError::NoSpace
        );
        assert_eq!(
            vfs.list("/", "/dev/pwm", None, &mut tiny).unwrap_err(),
            VfsError::NoSpace
        );
        assert_eq!(
            vfs.list("/", "/dev", None, &mut tiny).unwrap_err(),
            VfsError::NoSpace
        );
        let mut tiny_gpio2: ArrayDirSink<26> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/dev/gpio", None, &mut tiny_gpio2)
                .unwrap_err(),
            VfsError::NoSpace
        );
        let mut s: ArrayDirSink<4> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/dev/gpio/22/val", None, &mut s).unwrap_err(),
            VfsError::NotDirectory
        );

        assert_eq!(
            vfs.open("/", "/dev/gpio/22", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::IsDirectory
        );
        assert_eq!(
            vfs.open("/", "/dev/adc/temp", OpenFlags::WriteTruncate, None)
                .unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.open("/", "/dev/sys/reboot", OpenFlags::Read, None)
                .unwrap_err(),
            VfsError::PermissionDenied
        );

        // GPIO + wl0.
        write_all_dev(&mut vfs, "/dev/gpio/22/mode", b"out\n", &mut dev).unwrap();
        assert_eq!(
            read_to_string(&mut vfs, "/dev/gpio/22/mode", None, &mut dev),
            "out\n"
        );
        write_all_dev(&mut vfs, "/dev/gpio/22/val", b"1\n", &mut dev).unwrap();
        write_all_dev(&mut vfs, "/dev/gpio/wl0/val", b"1", &mut dev).unwrap();
        assert_eq!(
            read_to_string(&mut vfs, "/dev/gpio/22/val", None, &mut dev),
            "1\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/gpio/wl0/val", None, &mut dev),
            "1\n"
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/22/val", b"2", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/wl0/val", b"2", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/22/mode", b"bad", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/22/mode", b"\xff", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        dev.hal.gpio.fail_next = true;
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/22/mode", b"in", &mut dev).unwrap_err(),
            VfsError::IoError
        );
        dev.hal.gpio.fail_next = true;
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/22/val", b"1", &mut dev).unwrap_err(),
            VfsError::IoError
        );
        dev.hal.gpio.fail_next = true;
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/gpio/wl0/val", b"1", &mut dev).unwrap_err(),
            VfsError::IoError
        );
        dev.hal.gpio.fail_next = true;
        for err_path in ["/dev/gpio/22/mode", "/dev/gpio/22/val", "/dev/gpio/wl0/val"] {
            let h_err = vfs.open("/", err_path, OpenFlags::Read, None).unwrap();
            assert_eq!(
                vfs.poll_read(
                    h_err,
                    &mut [0; 8],
                    None,
                    &mut dev,
                    &mut Context::from_waker(Waker::noop())
                ),
                Poll::Ready(Err(VfsError::IoError))
            );
            vfs.close(h_err).unwrap();
        }
        dev.hal.gpio.fail_next = false;

        // PWM channels.
        write_all_dev(&mut vfs, "/dev/pwm/0/freq", b"2000\n", &mut dev).unwrap();
        write_all_dev(&mut vfs, "/dev/pwm/0/duty", b"5000", &mut dev).unwrap();
        write_all_dev(&mut vfs, "/dev/pwm/0/enable", b"1", &mut dev).unwrap();
        assert_eq!(
            read_to_string(&mut vfs, "/dev/pwm/0/freq", None, &mut dev),
            "2000\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/pwm/0/duty", None, &mut dev),
            "5000\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/pwm/0/enable", None, &mut dev),
            "1\n"
        );
        write_all_dev(&mut vfs, "/dev/pwm/0/enable", b"0", &mut dev).unwrap();
        assert_eq!(
            read_to_string(&mut vfs, "/dev/pwm/0/enable", None, &mut dev),
            "0\n"
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/freq", b"0", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/freq", b"bad", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/duty", b"20000", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/duty", b"bad", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/enable", b"2", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        dev.hal.pwm.fail = true;
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/freq", b"100", &mut dev).unwrap_err(),
            VfsError::IoError
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/duty", b"100", &mut dev).unwrap_err(),
            VfsError::IoError
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/pwm/0/enable", b"1", &mut dev).unwrap_err(),
            VfsError::IoError
        );
        for err_path in ["/dev/pwm/0/freq", "/dev/pwm/0/duty", "/dev/pwm/0/enable"] {
            let h_err = vfs.open("/", err_path, OpenFlags::Read, None).unwrap();
            assert_eq!(
                vfs.poll_read(
                    h_err,
                    &mut [0; 8],
                    None,
                    &mut dev,
                    &mut Context::from_waker(Waker::noop())
                ),
                Poll::Ready(Err(VfsError::IoError))
            );
            vfs.close(h_err).unwrap();
        }
        dev.hal.pwm.fail = false;

        // ADC + temp + Time uptime/wall/tick error paths.
        assert_eq!(
            read_to_string(&mut vfs, "/dev/adc/0", None, &mut dev),
            "1100\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/adc/1", None, &mut dev),
            "2200\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/adc/2", None, &mut dev),
            "3300\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/adc/temp", None, &mut dev),
            "24.3\n"
        );
        dev.hal.adc.fail = true;
        for err_path in ["/dev/adc/0", "/dev/adc/temp"] {
            let h_err = vfs.open("/", err_path, OpenFlags::Read, None).unwrap();
            assert_eq!(
                vfs.poll_read(
                    h_err,
                    &mut [0; 8],
                    None,
                    &mut dev,
                    &mut Context::from_waker(Waker::noop())
                ),
                Poll::Ready(Err(VfsError::IoError))
            );
            vfs.close(h_err).unwrap();
        }
        dev.hal.adc.fail = false;

        assert_eq!(
            read_to_string(&mut vfs, "/dev/time/uptime", None, &mut dev),
            "12\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/time/wall", None, &mut dev),
            "0\n"
        );
        write_all_dev(&mut vfs, "/dev/time/wall", b"1700000000\n", &mut dev).unwrap();
        assert_eq!(
            read_to_string(&mut vfs, "/dev/time/wall", None, &mut dev),
            "1700000000\n"
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/time/wall", b"bad", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/time/tick", b"0ms", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );

        // Wi-Fi status (Down, Ap, Up), scan, ctl.
        assert_eq!(
            read_to_string(&mut vfs, "/dev/net/wifi/status", None, &mut dev),
            "down\n"
        );
        dev.hal.net.state = WifiState::Ap {
            ip: [192, 168, 4, 1],
        };
        assert_eq!(
            read_to_string(&mut vfs, "/dev/net/wifi/status", None, &mut dev),
            "ap 192.168.4.1\n"
        );
        dev.hal.net.state = WifiState::Up {
            ip: [192, 168, 1, 42],
            rssi_dbm: -54,
        };
        assert_eq!(
            read_to_string(&mut vfs, "/dev/net/wifi/status", None, &mut dev),
            "up 192.168.1.42 rssi=-54\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/net/wifi/scan", None, &mut dev),
            "-54 WPA2 HomeNet\n"
        );
        dev.hal.net.fail = true;
        let hs_err = vfs
            .open("/", "/dev/net/wifi/scan", OpenFlags::Read, None)
            .unwrap();
        assert_eq!(
            vfs.poll_read(
                hs_err,
                &mut [0; 16],
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Err(VfsError::IoError))
        );
        vfs.close(hs_err).unwrap();
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/net/wifi/ctl", b"connect", &mut dev).unwrap_err(),
            VfsError::Busy
        );
        dev.hal.net.fail = false;
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/net/wifi/ctl", b"bad", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        write_all_dev(&mut vfs, "/dev/net/wifi/ctl", b"connect\n", &mut dev).unwrap();
        assert_eq!(dev.hal.net.last_cmd, Some(WifiCommand::Connect));

        // Console usb0, null, zero.
        let h_null = vfs
            .open("/", "/dev/console/null", OpenFlags::ReadWrite, None)
            .unwrap();
        assert_eq!(
            vfs.poll_write(
                h_null,
                b"drop",
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(4))
        );
        assert_eq!(
            vfs.poll_read(
                h_null,
                &mut [0; 4],
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(0))
        );
        vfs.close(h_null).unwrap();

        let h_zero = vfs
            .open("/", "/dev/console/zero", OpenFlags::ReadWrite, None)
            .unwrap();
        let mut zbuf = [0xFFu8; 4];
        assert_eq!(
            vfs.poll_read(
                h_zero,
                &mut zbuf,
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(4))
        );
        assert_eq!(zbuf, [0, 0, 0, 0]);
        assert_eq!(
            vfs.poll_read(
                h_zero,
                &mut [],
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(0))
        );
        assert_eq!(
            vfs.poll_write(
                h_zero,
                b"abc",
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(3))
        );
        vfs.close(h_zero).unwrap();

        let h_usb = vfs
            .open("/", "/dev/console/usb0", OpenFlags::ReadWrite, None)
            .unwrap();
        let mut ubuf = [0u8; 4];
        assert!(matches!(
            vfs.poll_read(
                h_usb,
                &mut ubuf,
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Pending
        ));
        dev.hal.console.rx.extend(b"ok");
        assert_eq!(
            vfs.poll_read(
                h_usb,
                &mut ubuf,
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(2))
        );
        assert_eq!(&ubuf[..2], b"ok");
        assert_eq!(
            vfs.poll_write(
                h_usb,
                b"hi",
                None,
                &mut dev,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Ok(2))
        );
        assert_eq!(dev.hal.console.tx.as_slice(), b"hi");
        vfs.close(h_usb).unwrap();

        // /dev/sys/{mem, jobs, reboot}.
        assert_eq!(
            read_to_string(&mut vfs, "/dev/sys/mem", None, &mut dev),
            "tasks=2/32 pipes=1/8 tmp=256/16384 flash=4/256\n"
        );
        assert_eq!(
            read_to_string(&mut vfs, "/dev/sys/jobs", None, &mut dev),
            "1 watch 500 cat /dev/adc/temp\n"
        );
        write_all_dev(&mut vfs, "/dev/sys/reboot", b"bootsel\n", &mut dev).unwrap();
        assert_eq!(dev.hal.sys.last_reboot, Some(RebootMode::Bootsel));
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/sys/reboot", b"bad", &mut dev).unwrap_err(),
            VfsError::InvalidInput
        );
        dev.hal.sys.fail_reboot = true;
        assert_eq!(
            write_all_dev(&mut vfs, "/dev/sys/reboot", b"now", &mut dev).unwrap_err(),
            VfsError::Busy
        );
    }

    #[test]
    fn async_edge_tick_and_async_file_helpers() {
        let vfs = RefCell::new(Vfs::new(&[]));
        let hal = RefCell::new(MockHal::new());
        hal.borrow_mut().clock.now_us = 0;
        let timers = TimerQueue::new();

        // Test async read_async / write_async on /tmp plus streaming edge and tick with tiny buffer splits.
        let h_tmp = vfs
            .borrow_mut()
            .open("/", "/tmp/async_f", OpenFlags::WriteTruncate, None)
            .unwrap();
        let edge_done = Cell::new(false);
        let tick_done = Cell::new(false);
        let tmp_done = Cell::new(false);

        let h_edge = vfs
            .borrow_mut()
            .open("/", "/dev/gpio/15/edge", OpenFlags::Read, None)
            .unwrap();
        let h_tick = vfs
            .borrow_mut()
            .open("/", "/dev/time/tick", OpenFlags::ReadWrite, None)
            .unwrap();

        {
            let mut exec = pin!(Executor::new());
            exec.as_mut()
                .spawn(std::boxed::Box::pin(async {
                    // Read "falling\n" in two 4-byte chunks without holding RefMut across .await.
                    let mut b1 = [0u8; 4];
                    let mut b2 = [0u8; 4];
                    assert_eq!(
                        core::future::poll_fn(|cx| {
                            let mut d = hal.borrow_mut();
                            let mut ctx = DevContext {
                                hal: &mut *d,
                                timers: &timers,
                                jobs_text: "",
                            };
                            vfs.borrow_mut()
                                .poll_read(h_edge, &mut b1, None, &mut ctx, cx)
                        })
                        .await,
                        Ok(4)
                    );
                    assert_eq!(
                        core::future::poll_fn(|cx| {
                            let mut d = hal.borrow_mut();
                            let mut ctx = DevContext {
                                hal: &mut *d,
                                timers: &timers,
                                jobs_text: "",
                            };
                            vfs.borrow_mut()
                                .poll_read(h_edge, &mut b2, None, &mut ctx, cx)
                        })
                        .await,
                        Ok(4)
                    );
                    assert_eq!(&b1, b"fall");
                    assert_eq!(&b2, b"ing\n");

                    assert_eq!(
                        core::future::poll_fn(|cx| {
                            let mut d = hal.borrow_mut();
                            let mut ctx = DevContext {
                                hal: &mut *d,
                                timers: &timers,
                                jobs_text: "",
                            };
                            vfs.borrow_mut()
                                .poll_read(h_edge, &mut b1, None, &mut ctx, cx)
                        })
                        .await,
                        Err(VfsError::IoError)
                    );
                    edge_done.set(true);
                })
                    as core::pin::Pin<
                        std::boxed::Box<dyn core::future::Future<Output = ()>>,
                    >)
                .unwrap();

            exec.as_mut()
                .spawn(std::boxed::Box::pin(async {
                    let mut t1 = [0u8; 1];
                    let mut t2 = [0u8; 4];
                    assert_eq!(
                        core::future::poll_fn(|cx| {
                            let mut d = hal.borrow_mut();
                            let mut ctx = DevContext {
                                hal: &mut *d,
                                timers: &timers,
                                jobs_text: "",
                            };
                            vfs.borrow_mut()
                                .poll_write(h_tick, b"50ms\n", None, &mut ctx, cx)
                        })
                        .await,
                        Ok(5)
                    );
                    assert_eq!(
                        core::future::poll_fn(|cx| {
                            let mut d = hal.borrow_mut();
                            let mut ctx = DevContext {
                                hal: &mut *d,
                                timers: &timers,
                                jobs_text: "",
                            };
                            vfs.borrow_mut()
                                .poll_read(h_tick, &mut t1, None, &mut ctx, cx)
                        })
                        .await,
                        Ok(1)
                    );
                    assert_eq!(
                        core::future::poll_fn(|cx| {
                            let mut d = hal.borrow_mut();
                            let mut ctx = DevContext {
                                hal: &mut *d,
                                timers: &timers,
                                jobs_text: "",
                            };
                            vfs.borrow_mut()
                                .poll_read(h_tick, &mut t2, None, &mut ctx, cx)
                        })
                        .await,
                        Ok(1)
                    );
                    assert_eq!(&t1, b"1");
                    assert_eq!(&t2[..1], b"\n");
                    tick_done.set(true);
                }))
                .unwrap();

            // Round 1: edge parks on GPIO waker, tick arms 50ms timer.
            {
                let clock_snap = MockClock {
                    now_us: hal.borrow().clock.now_us,
                    wall: None,
                };
                exec.as_mut().poll_once(&clock_snap, &timers);
            }
            assert!(!edge_done.get());
            assert!(!tick_done.get());

            // Deliver falling edge + IoError and advance clock to 50_000us.
            hal.borrow_mut().gpio.push_edge(Ok(GpioEdge::Falling));
            hal.borrow_mut().gpio.push_edge(Err(HalError::IoError));
            hal.borrow_mut().clock.now_us = 50_000;
            {
                let clock_snap = MockClock {
                    now_us: 50_000,
                    wall: None,
                };
                exec.as_mut().run_until_idle(&clock_snap, &timers, 10);
            }
            assert!(edge_done.get());
            assert!(tick_done.get());
        }

        // Cover direct `read_async` and `write_async` helpers without RefCell.
        {
            let mut own_vfs = vfs.into_inner();
            let mut own_hal = hal.into_inner();
            let mut ctx = DevContext {
                hal: &mut own_hal,
                timers: &timers,
                jobs_text: "",
            };
            let mut exec_direct = pin!(Executor::new());
            exec_direct
                .as_mut()
                .spawn(async {
                    let n = own_vfs
                        .write_async(h_tmp, b"abc", None, &mut ctx)
                        .await
                        .unwrap();
                    assert_eq!(n, 3);
                    own_vfs.close(h_tmp).unwrap();
                    let hr = own_vfs
                        .open("/", "/tmp/async_f", OpenFlags::Read, None)
                        .unwrap();
                    let mut buf = [0u8; 4];
                    assert_eq!(
                        own_vfs.read_async(hr, &mut buf, None, &mut ctx).await,
                        Ok(3)
                    );
                    own_vfs.close(hr).unwrap();
                    tmp_done.set(true);
                })
                .unwrap();
            let snap = MockClock {
                now_us: 50_000,
                wall: None,
            };
            exec_direct.as_mut().run_until_idle(&snap, &timers, 4);
            assert!(tmp_done.get());
        }

        // Cover default tick period initialization (next_tick_us == None) and TimerFull -> Busy.
        let mut vfs2 = Vfs::new(&[]);
        let h_t2 = vfs2
            .open("/", "/dev/time/tick", OpenFlags::Read, None)
            .unwrap();
        let dummy_clock = MockClock {
            now_us: 0,
            wall: None,
        };
        let mut h2 = MockHal::new();
        h2.clock.now_us = 0;
        let tq2 = TimerQueue::new();
        let mut held_sleeps = Vec::new();
        for i in 0..pico_exec::MAX_TIMERS {
            held_sleeps.push(tq2.sleep_us(&dummy_clock, i as u64 + 10).unwrap());
        }
        let mut d2 = DevContext {
            hal: &mut h2,
            timers: &tq2,
            jobs_text: "",
        };
        assert_eq!(
            vfs2.poll_read(
                h_t2,
                &mut [0u8; 8],
                None,
                &mut d2,
                &mut Context::from_waker(Waker::noop())
            ),
            Poll::Ready(Err(VfsError::Busy))
        );
    }

    #[test]
    fn mounted_etc_flashfs_persistence_and_factory_reset() {
        use pico_flashfs::FlashFsError;

        let all_errs = [
            (FlashFsError::NotFound, VfsError::NotFound),
            (FlashFsError::Unformatted, VfsError::NotFound),
            (FlashFsError::Erased, VfsError::NotFound),
            (FlashFsError::AlreadyExists, VfsError::AlreadyExists),
            (FlashFsError::NotADirectory, VfsError::NotDirectory),
            (FlashFsError::IsADirectory, VfsError::IsDirectory),
            (FlashFsError::DirectoryNotEmpty, VfsError::NotEmpty),
            (FlashFsError::NoSpace, VfsError::NoSpace),
            (FlashFsError::InvalidPath, VfsError::InvalidInput),
            (FlashFsError::InvalidLength, VfsError::InvalidInput),
            (FlashFsError::BufferTooSmall, VfsError::InvalidInput),
            (FlashFsError::Hal(HalError::Busy), VfsError::Busy),
            (FlashFsError::InvalidMagic, VfsError::IoError),
            (FlashFsError::CorruptCrc, VfsError::IoError),
            (FlashFsError::InvalidKind, VfsError::IoError),
        ];
        for (fe, ve) in all_errs {
            assert_eq!(map_flashfs_err(fe), ve);
        }

        // Mounting 0-sector flash fails cleanly; factory_reset_etc when unmounted is a no-op.
        let mut vfs = Vfs::new(&["cat"]);
        let mut bad_flash = MockFlash::empty();
        assert_eq!(
            vfs.mount_etc(&mut bad_flash).unwrap_err(),
            VfsError::InvalidInput
        );
        vfs.factory_reset_etc(&mut bad_flash).unwrap();

        // Mount 4-sector flash at /etc and test FlashMount trait + Vfs *_with_flash paths
        let mut hal = MockHal::new();
        hal.flash = MockFlash::with_sectors(4);
        let mut fl_unmounted = MockFlash::with_sectors(4);
        assert_eq!(
            vfs.open_with_flash("/", "/etc/nope", OpenFlags::Read, None, &mut fl_unmounted)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.mkdir_with_flash("/", "/etc/nope", None, &mut fl_unmounted)
                .unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.remove_with_flash("/", "/etc/nope", None, &mut fl_unmounted)
                .unwrap_err(),
            VfsError::PermissionDenied
        );

        vfs.mount_etc(&mut hal.flash).unwrap();
        assert_eq!(vfs.etc_sector_usage(), Some((1, 4)));

        // Calls without passing flash fall back to NotFound/PermissionDenied for open/mkdir/remove
        assert_eq!(
            vfs.open("/", "/etc/a", OpenFlags::WriteTruncate, None)
                .unwrap_err(),
            VfsError::NotFound
        );
        assert_eq!(
            vfs.mkdir("/", "/etc/d", None).unwrap_err(),
            VfsError::PermissionDenied
        );
        assert_eq!(
            vfs.remove("/", "/etc/d", None).unwrap_err(),
            VfsError::PermissionDenied
        );

        // mkdir / write / read / list / stat / remove via *_with_flash
        vfs.mkdir_with_flash("/", "/etc/www", None, &mut hal.flash)
            .unwrap();
        let hw = vfs
            .open_with_flash(
                "/",
                "/etc/www/index.html",
                OpenFlags::WriteTruncate,
                None,
                &mut hal.flash,
            )
            .unwrap();
        let timers = TimerQueue::new();
        let mut dev = DevContext {
            hal: &mut hal,
            timers: &timers,
            jobs_text: "",
        };
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert_eq!(
            vfs.poll_write(hw, b"hi!", None, &mut dev, &mut cx),
            Poll::Ready(Ok(3))
        );
        vfs.close(hw).unwrap();

        let st = vfs.stat("/", "/etc/www/index.html", None).unwrap();
        assert_eq!(st.kind, NodeKind::File);
        assert_eq!(st.size, 3);
        let st_root = vfs.stat("/", "/etc", None).unwrap();
        assert_eq!(st_root.kind, NodeKind::Directory);

        let mut dir_entries: ArrayDirSink<4> = ArrayDirSink::new();
        vfs.list("/", "/etc/www", None, &mut dir_entries).unwrap();
        assert_eq!(dir_entries.len(), 1);
        assert_eq!(dir_entries.entries()[0].name(), "index.html");

        // DirSink overflow pushes error back cleanly via list_flashfs
        let mut tiny_sink: ArrayDirSink<0> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/etc", None, &mut tiny_sink).unwrap_err(),
            VfsError::NoSpace
        );
        // Non-existent /etc subdirectory exercises list_flashfs error mapping
        let mut big_sink: ArrayDirSink<4> = ArrayDirSink::new();
        assert_eq!(
            vfs.list("/", "/etc/no_such_dir", None, &mut big_sink)
                .unwrap_err(),
            VfsError::NotFound
        );

        // /dev/sys/mem reports live flash sectors when /etc is mounted
        let mem = read_to_string(&mut vfs, "/dev/sys/mem", None, &mut dev);
        assert!(mem.ends_with("flash=1/4\n"), "got: {mem}");

        // Exercise FlashMount trait methods directly via a second FlashFs handle
        let mut fm_flash = MockFlash::with_sectors(4);
        let mut fm_fs = pico_flashfs::FlashFs::format(&mut fm_flash).unwrap();
        {
            let mut fm = FlashMount::new(&mut fm_fs, &mut fm_flash);
            fm.mkdir("d").unwrap();
            assert_eq!(fm.stat("d").unwrap().kind, NodeKind::Directory);
            assert_eq!(fm.write_at("d/f", 0, b"xyz", true, false), Ok(3));
            let mut out = [0u8; 8];
            assert_eq!(fm.read_at("d/f", 0, &mut out), Ok(3));
            let mut ds: ArrayDirSink<4> = ArrayDirSink::new();
            fm.list("d", &mut ds).unwrap();
            assert!(fm.usage_bytes().0 > 0);
            fm.remove("d/f").unwrap();
            fm.remove("d").unwrap();

            // Filename > MAX_NAME_LEN returns InvalidInput on list_flashfs
            let long_name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            fm.write_at(long_name, 0, b"", true, false).unwrap();
            let mut long_sink: ArrayDirSink<4> = ArrayDirSink::new();
            assert_eq!(
                fm.list("", &mut long_sink).unwrap_err(),
                VfsError::InvalidInput
            );
            fm.remove(long_name).unwrap();
        }

        // Open handle to /etc file remains valid across remount, then gets closed & wiped on factory-reset
        let h_read = vfs
            .open_with_flash(
                "/",
                "/etc/www/index.html",
                OpenFlags::Read,
                None,
                &mut dev.hal.flash,
            )
            .unwrap();
        let mut rbuf = [0u8; 8];
        assert_eq!(
            vfs.poll_read(h_read, &mut rbuf, None, &mut dev, &mut cx),
            Poll::Ready(Ok(3))
        );
        assert_eq!(&rbuf[..3], b"hi!");

        // Poll read/write error propagation on mounted flash
        dev.hal.flash.fail_program = true;
        assert_eq!(
            vfs.poll_write(h_read, b"x", None, &mut dev, &mut cx),
            Poll::Ready(Err(VfsError::PermissionDenied))
        );
        let hw2 = vfs
            .open_with_flash(
                "/",
                "/etc/f",
                OpenFlags::WriteAppend,
                None,
                &mut dev.hal.flash,
            )
            .unwrap_err();
        assert_eq!(hw2, VfsError::IoError);
        dev.hal.flash.fail_program = false;
        let hw3 = vfs
            .open_with_flash(
                "/",
                "/etc/f2",
                OpenFlags::WriteTruncate,
                None,
                &mut dev.hal.flash,
            )
            .unwrap();
        dev.hal.flash.fail_program = true;
        assert_eq!(
            vfs.poll_write(hw3, b"fail", None, &mut dev, &mut cx),
            Poll::Ready(Err(VfsError::IoError))
        );
        dev.hal.flash.fail_program = false;
        vfs.close(hw3).unwrap();

        let h_bad_read = vfs
            .open_with_flash(
                "/",
                "/etc/no_such_file",
                OpenFlags::Read,
                None,
                &mut dev.hal.flash,
            )
            .unwrap_err();
        assert_eq!(h_bad_read, VfsError::NotFound);
        assert_eq!(
            vfs.poll_read(h_read, &mut rbuf, None, &mut dev, &mut cx),
            Poll::Ready(Ok(0))
        );
        // Trigger read error inside poll_read on mounted flash by truncating/failing erase/etc. — remove file via remove_with_flash
        vfs.close(h_read).unwrap();
        vfs.mkdir_with_flash("/", "/etc/sub", None, &mut dev.hal.flash)
            .unwrap();
        vfs.remove_with_flash("/", "/etc/sub", None, &mut dev.hal.flash)
            .unwrap();

        // Remount fresh Vfs over same flash bytes and verify /etc/www/index.html survived
        let mut vfs_remount = Vfs::new(&["cat"]);
        vfs_remount.mount_etc(&mut dev.hal.flash).unwrap();
        let h_keep = vfs_remount
            .open_with_flash(
                "/",
                "/etc/www/index.html",
                OpenFlags::Read,
                None,
                &mut dev.hal.flash,
            )
            .unwrap();
        let h_tmp = vfs_remount
            .open("/", "/tmp/t", OpenFlags::WriteTruncate, None)
            .unwrap();
        let mut rbuf2 = [0u8; 8];
        assert_eq!(
            vfs_remount.poll_read(h_keep, &mut rbuf2, None, &mut dev, &mut cx),
            Poll::Ready(Ok(3))
        );
        assert_eq!(&rbuf2[..3], b"hi!");

        // Invalid UTF-8 on /dev/sys/reboot -> InvalidInput; erase failure during factory-reset -> IoError
        assert_eq!(
            write_all_dev(&mut vfs_remount, "/dev/sys/reboot", &[0xFF, 0xFE], &mut dev)
                .unwrap_err(),
            VfsError::InvalidInput
        );
        dev.hal.flash.fail_erase = true;
        assert_eq!(
            write_all_dev(
                &mut vfs_remount,
                "/dev/sys/reboot",
                b"factory-reset\n",
                &mut dev
            )
            .unwrap_err(),
            VfsError::IoError
        );
        dev.hal.flash.fail_erase = false;

        // Clean `echo factory-reset > /dev/sys/reboot` closes h_keep, wipes /etc, leaves /tmp handle active, calls SysControl::factory_reset
        write_all_dev(
            &mut vfs_remount,
            "/dev/sys/reboot",
            b"factory-reset\n",
            &mut dev,
        )
        .unwrap();
        assert_eq!(dev.hal.sys.last_reboot, Some(RebootMode::FactoryReset));
        assert_eq!(
            vfs_remount.poll_read(h_keep, &mut rbuf2, None, &mut dev, &mut cx),
            Poll::Ready(Err(VfsError::NotFound))
        );
        assert_eq!(
            vfs_remount
                .stat("/", "/etc/www/index.html", None)
                .unwrap_err(),
            VfsError::NotFound
        );
        vfs_remount.close(h_tmp).unwrap();

        // Read error on flash inside poll_read after valid open (simulated via empty flash slice shrink or corrupted read?)
        let h_empty = vfs_remount
            .open_with_flash(
                "/",
                "/etc/z",
                OpenFlags::WriteTruncate,
                None,
                &mut dev.hal.flash,
            )
            .unwrap();
        assert_eq!(
            vfs_remount.poll_write(h_empty, b"data", None, &mut dev, &mut cx),
            Poll::Ready(Ok(4))
        );
        vfs_remount.close(h_empty).unwrap();
        let h_r_err = vfs_remount
            .open_with_flash("/", "/etc/z", OpenFlags::Read, None, &mut dev.hal.flash)
            .unwrap();
        dev.hal.flash.data.clear(); // shrink flash so read returns OutOfBounds -> InvalidInput
        assert_eq!(
            vfs_remount.poll_read(h_r_err, &mut rbuf2, None, &mut dev, &mut cx),
            Poll::Ready(Err(VfsError::InvalidInput))
        );
        vfs_remount.close(h_r_err).unwrap();
    }
}
