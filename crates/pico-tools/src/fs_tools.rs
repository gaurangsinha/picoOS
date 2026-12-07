use core::task::{Context, Poll};

use pico_hal_traits::HalBundle;
use pico_shell::{ExecEnv, ExpandedCommand, StageIo};
use pico_vfs::{DirEntry, DirSink, FileHandle, NodeKind, OpenFlags, Vfs, VfsError, MAX_PATH_LEN};

use crate::common::{
    copy_path_into, fail_shell, fail_vfs, path_str, push_bytes, push_u64_dec, write_slice_step,
};

struct EntryPicker {
    skip: usize,
    picked: Option<DirEntry>,
}

impl DirSink for EntryPicker {
    fn push(&mut self, entry: DirEntry) -> Result<(), VfsError> {
        if self.skip == 0 {
            if self.picked.is_none() {
                self.picked = Some(entry);
            }
        } else {
            self.skip -= 1;
        }
        Ok(())
    }
}

pub(crate) struct LsTask {
    path: [u8; MAX_PATH_LEN],
    path_len: u8,
    offset: u16,
    initialized: bool,
    single_file: bool,
    line: [u8; 40],
    pos: u8,
    len: u8,
}

pub(crate) fn build_ls(cmd: &ExpandedCommand) -> Result<LsTask, &'static str> {
    if cmd.argc() > 2 {
        return Err("usage: ls [path]\n");
    }
    build_ls_opt(cmd.arg(1))
}

pub(crate) fn build_ls_opt(arg: Option<&str>) -> Result<LsTask, &'static str> {
    let mut path = [0u8; MAX_PATH_LEN];
    let path_len = if let Some(arg) = arg {
        if arg.starts_with('-') {
            return Err("ls: unknown option\n");
        }
        copy_path_into(&mut path, arg)?
    } else {
        let [first, ..] = &mut path;
        *first = b'.';
        1
    };
    Ok(LsTask {
        path,
        path_len,
        offset: 0,
        initialized: false,
        single_file: false,
        line: [0; 40],
        pos: 0,
        len: 0,
    })
}

impl LsTask {
    pub(crate) fn reset(&mut self) {
        self.offset = 0;
        self.initialized = false;
        self.single_file = false;
        self.pos = 0;
        self.len = 0;
    }

    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        let target = path_str(&self.path, self.path_len);
        if !self.initialized {
            let stat = match env.vfs.stat(env.env.cwd(), target, env.etc.as_deref()) {
                Ok(s) => s,
                Err(e) => return fail_vfs(io, env, cx, e),
            };
            self.initialized = true;
            if stat.kind != NodeKind::Directory {
                self.single_file = true;
                let base = target.rsplit('/').next().unwrap_or(target);
                let mut l = 0usize;
                push_bytes(&mut self.line, &mut l, base.as_bytes());
                push_bytes(&mut self.line, &mut l, b"\n");
                self.pos = 0;
                self.len = l as u8;
            }
        }

        loop {
            while self.pos < self.len {
                let slice = self
                    .line
                    .get(usize::from(self.pos)..usize::from(self.len))
                    .unwrap_or(&[]);
                match io.poll_write(env, slice, cx) {
                    Poll::Ready(Ok(n)) => self.pos += n as u8,
                    Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                    Poll::Pending => return Poll::Pending,
                }
            }
            if self.single_file {
                return Poll::Ready(0);
            }

            let mut picker = EntryPicker {
                skip: usize::from(self.offset),
                picked: None,
            };
            let _ = env
                .vfs
                .list(env.env.cwd(), target, env.etc.as_deref(), &mut picker);
            let Some(entry) = picker.picked else {
                return Poll::Ready(0);
            };
            self.offset += 1;
            let mut l = 0usize;
            push_bytes(&mut self.line, &mut l, entry.name().as_bytes());
            if entry.kind == NodeKind::Directory {
                push_bytes(&mut self.line, &mut l, b"/");
            }
            push_bytes(&mut self.line, &mut l, b"\n");
            self.pos = 0;
            self.len = l as u8;
        }
    }
}

pub(crate) enum CpTask {
    Open {
        src: [u8; MAX_PATH_LEN],
        src_len: u8,
        dst: [u8; MAX_PATH_LEN],
        dst_len: u8,
    },
    Copy {
        src_fh: FileHandle,
        dst_fh: FileHandle,
        buf: [u8; 64],
        pos: u8,
        len: u8,
        eof: bool,
    },
}

pub(crate) fn build_cp(cmd: &ExpandedCommand) -> Result<CpTask, &'static str> {
    if cmd.arg(1).is_some_and(|a| a.starts_with('-')) {
        return Err("cp: unknown option\n");
    }
    let Some(src_arg) = cmd.arg(1) else {
        return Err("usage: cp <src> <dst>\n");
    };
    let Some(dst_arg) = cmd.arg(2) else {
        return Err("usage: cp <src> <dst>\n");
    };
    if cmd.argc() != 3 || dst_arg.starts_with('-') {
        return Err("usage: cp <src> <dst>\n");
    }
    let mut src = [0u8; MAX_PATH_LEN];
    let mut dst = [0u8; MAX_PATH_LEN];
    let src_len = copy_path_into(&mut src, src_arg)?;
    let dst_len = copy_path_into(&mut dst, dst_arg)?;
    Ok(CpTask::Open {
        src,
        src_len,
        dst,
        dst_len,
    })
}

impl CpTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            match self {
                Self::Open {
                    src,
                    src_len,
                    dst,
                    dst_len,
                } => {
                    let s_path = path_str(src, *src_len);
                    let d_path = path_str(dst, *dst_len);
                    let src_fh = match env.vfs.open_with_flash(
                        env.env.cwd(),
                        s_path,
                        OpenFlags::Read,
                        env.etc.as_deref_mut(),
                        env.dev.hal.flash_mut(),
                    ) {
                        Ok(fh) => fh,
                        Err(e) => return fail_vfs(io, env, cx, e),
                    };
                    let dst_fh = match env.vfs.open_with_flash(
                        env.env.cwd(),
                        d_path,
                        OpenFlags::WriteTruncate,
                        env.etc.as_deref_mut(),
                        env.dev.hal.flash_mut(),
                    ) {
                        Ok(fh) => fh,
                        Err(e) => {
                            let _ = env.vfs.close(src_fh);
                            return fail_vfs(io, env, cx, e);
                        }
                    };
                    *self = Self::Copy {
                        src_fh,
                        dst_fh,
                        buf: [0; 64],
                        pos: 0,
                        len: 0,
                        eof: false,
                    };
                }
                Self::Copy {
                    src_fh,
                    dst_fh,
                    buf,
                    pos,
                    len,
                    eof,
                } => {
                    if *pos < *len {
                        let slice = buf.get(usize::from(*pos)..usize::from(*len)).unwrap_or(&[]);
                        match env.vfs.poll_write(
                            *dst_fh,
                            slice,
                            env.etc.as_deref_mut(),
                            env.dev,
                            cx,
                        ) {
                            Poll::Ready(Ok(n)) => *pos += n as u8,
                            Poll::Ready(Err(e)) => {
                                let _ = env.vfs.close(*src_fh);
                                let _ = env.vfs.close(*dst_fh);
                                return fail_vfs(io, env, cx, e);
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                        continue;
                    }
                    if *eof {
                        let _ = env.vfs.close(*src_fh);
                        let _ = env.vfs.close(*dst_fh);
                        return Poll::Ready(0);
                    }
                    match env
                        .vfs
                        .poll_read(*src_fh, buf, env.etc.as_deref(), env.dev, cx)
                    {
                        Poll::Ready(Ok(0)) => *eof = true,
                        Poll::Ready(Ok(n)) => {
                            *pos = 0;
                            *len = n as u8;
                        }
                        Poll::Ready(Err(e)) => {
                            let _ = env.vfs.close(*src_fh);
                            let _ = env.vfs.close(*dst_fh);
                            return fail_vfs(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Copy { src_fh, dst_fh, .. } = self {
            let _ = vfs.close(*src_fh);
            let _ = vfs.close(*dst_fh);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SimpleFsOp {
    Mkdir,
    Rm,
    Stat,
}

pub(crate) enum SimpleFsTask {
    Op {
        op: SimpleFsOp,
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
    },
    Out {
        buf: [u8; 96],
        len: u8,
        pos: u16,
    },
}

pub(crate) fn build_simple_fs(
    op: SimpleFsOp,
    cmd: &ExpandedCommand,
    usage: &'static str,
) -> Result<SimpleFsTask, &'static str> {
    let Some(arg1) = cmd.arg(1) else {
        return Err(usage);
    };
    if arg1.starts_with('-') || cmd.argc() != 2 {
        return Err(usage);
    }
    let mut path = [0u8; MAX_PATH_LEN];
    let path_len = copy_path_into(&mut path, arg1)?;
    Ok(SimpleFsTask::Op { op, path, path_len })
}

impl SimpleFsTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        match self {
            Self::Op { op, path, path_len } => {
                let target = path_str(path, *path_len);
                match op {
                    SimpleFsOp::Mkdir => {
                        match env.vfs.mkdir_with_flash(
                            env.env.cwd(),
                            target,
                            env.etc.as_deref_mut(),
                            env.dev.hal.flash_mut(),
                        ) {
                            Ok(()) => Poll::Ready(0),
                            Err(e) => fail_vfs(io, env, cx, e),
                        }
                    }
                    SimpleFsOp::Rm => {
                        match env.vfs.remove_with_flash(
                            env.env.cwd(),
                            target,
                            env.etc.as_deref_mut(),
                            env.dev.hal.flash_mut(),
                        ) {
                            Ok(()) => Poll::Ready(0),
                            Err(e) => fail_vfs(io, env, cx, e),
                        }
                    }
                    SimpleFsOp::Stat => {
                        match env.vfs.stat(env.env.cwd(), target, env.etc.as_deref()) {
                            Ok(st) => {
                                let mut buf = [0u8; 96];
                                let mut len = 0usize;
                                let kind_str = match st.kind {
                                    NodeKind::Directory => "dir",
                                    NodeKind::File => "file",
                                    NodeKind::Device => "dev",
                                };
                                push_bytes(&mut buf, &mut len, b"kind=");
                                push_bytes(&mut buf, &mut len, kind_str.as_bytes());
                                push_bytes(&mut buf, &mut len, b" size=");
                                push_u64_dec(&mut buf, &mut len, st.size as u64);
                                push_bytes(&mut buf, &mut len, b" mode=");
                                let r_ch = if st.readable { b"r" } else { b"-" };
                                let w_ch = if st.writable { b"w" } else { b"-" };
                                push_bytes(&mut buf, &mut len, r_ch);
                                push_bytes(&mut buf, &mut len, w_ch);
                                push_bytes(&mut buf, &mut len, b"\n");
                                *self = Self::Out {
                                    buf,
                                    len: len as u8,
                                    pos: 0,
                                };
                                self.poll_step(io, env, cx)
                            }
                            Err(e) => fail_vfs(io, env, cx, e),
                        }
                    }
                }
            }
            Self::Out { buf, len, pos } => {
                write_slice_step(io, env, buf, usize::from(*len), pos, cx)
            }
        }
    }
}
