use core::task::{Context, Poll};

use pico_hal_traits::HalBundle;
use pico_shell::{ExecEnv, ExpandedCommand, StageIo};
use pico_vfs::{parse_u16, FileHandle, OpenFlags, Vfs, MAX_PATH_LEN};

use crate::common::{copy_path_into, fail_shell, fail_vfs, path_str, push_bytes, write_slice_step};

pub(crate) const ECHO_BUF_LEN: usize = 256;
pub(crate) const CAT_PATHS_LEN: usize = 224;
pub(crate) const TAIL_RING_LEN: usize = 240;

pub(crate) struct EchoTask {
    buf: [u8; ECHO_BUF_LEN],
    len: u16,
    pos: u16,
}

pub(crate) fn build_echo(cmd: &ExpandedCommand) -> Result<EchoTask, &'static str> {
    let mut no_nl = false;
    let mut start = 1usize;
    if cmd.arg(1) == Some("-n") {
        no_nl = true;
        start = 2;
    }
    let mut buf = [0u8; ECHO_BUF_LEN];
    let mut len = 0usize;
    for i in start..cmd.argc() {
        let arg = cmd.arg(i).unwrap_or("");
        if i > start {
            push_echo_checked(&mut buf, &mut len, b" ")?;
        }
        push_echo_checked(&mut buf, &mut len, arg.as_bytes())?;
    }
    if !no_nl {
        push_echo_checked(&mut buf, &mut len, b"\n")?;
    }
    Ok(EchoTask {
        buf,
        len: len as u16,
        pos: 0,
    })
}

fn push_echo_checked(
    buf: &mut [u8; ECHO_BUF_LEN],
    len: &mut usize,
    src: &[u8],
) -> Result<(), &'static str> {
    if *len + src.len() > ECHO_BUF_LEN {
        return Err("echo: output too long\n");
    }
    push_bytes(buf, len, src);
    Ok(())
}

impl EchoTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        write_slice_step(io, env, &self.buf, usize::from(self.len), &mut self.pos, cx)
    }
}

pub(crate) struct CatTask {
    paths: [u8; CAT_PATHS_LEN],
    paths_len: u8,
    path_pos: u8,
    fh: Option<FileHandle>,
    buf: [u8; 64],
    pos: u8,
    len: u8,
    eof: bool,
}

pub(crate) fn build_cat(cmd: &ExpandedCommand) -> Result<CatTask, &'static str> {
    let mut paths = [0u8; CAT_PATHS_LEN];
    let mut paths_len = 0usize;
    for i in 1..cmd.argc() {
        let arg = cmd.arg(i).unwrap_or("");
        if arg.starts_with('-') {
            return Err("cat: unknown option\n");
        }
        if arg.is_empty() || paths_len + arg.len() + 1 > CAT_PATHS_LEN {
            return Err("cat: path capacity exceeded\n");
        }
        push_bytes(&mut paths, &mut paths_len, arg.as_bytes());
        push_bytes(&mut paths, &mut paths_len, b"\0");
    }
    Ok(CatTask {
        paths,
        paths_len: paths_len as u8,
        path_pos: 0,
        fh: None,
        buf: [0; 64],
        pos: 0,
        len: 0,
        eof: false,
    })
}

impl CatTask {
    fn next_path(&self) -> &str {
        let pos = usize::from(self.path_pos);
        let end = usize::from(self.paths_len);
        let slice = self.paths.get(pos..end).unwrap_or(&[]);
        let mut null_rel = slice.len();
        for (idx, &b) in slice.iter().enumerate() {
            if b == 0 {
                null_rel = idx;
                break;
            }
        }
        let seg = slice.get(..null_rel).unwrap_or(&[]);
        core::str::from_utf8(seg).unwrap_or("")
    }

    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            if self.pos < self.len {
                let slice = self
                    .buf
                    .get(usize::from(self.pos)..usize::from(self.len))
                    .unwrap_or(&[]);
                match io.poll_write(env, slice, cx) {
                    Poll::Ready(Ok(n)) => self.pos += n as u8,
                    Poll::Ready(Err(e)) => {
                        close_opt_fh(env.vfs, &mut self.fh);
                        return fail_shell(io, env, cx, e);
                    }
                    Poll::Pending => return Poll::Pending,
                }
                continue;
            }

            if self.eof {
                close_opt_fh(env.vfs, &mut self.fh);
                if self.path_pos >= self.paths_len {
                    return Poll::Ready(0);
                }
                self.eof = false;
            }

            if self.fh.is_none() && self.paths_len > 0 {
                let path = self.next_path();
                match env.vfs.open_with_flash(
                    env.env.cwd(),
                    path,
                    OpenFlags::Read,
                    env.etc.as_deref_mut(),
                    env.dev.hal.flash_mut(),
                ) {
                    Ok(fh) => {
                        self.path_pos += (path.len() + 1) as u8;
                        self.fh = Some(fh);
                    }
                    Err(e) => return fail_vfs(io, env, cx, e),
                }
            }

            let rd = read_source_or_stdin(self.fh, io, env, &mut self.buf, cx);
            match rd {
                Poll::Ready(Ok(0)) => self.eof = true,
                Poll::Ready(Ok(n)) => {
                    self.pos = 0;
                    self.len = n as u8;
                }
                Poll::Ready(Err(e)) => {
                    close_opt_fh(env.vfs, &mut self.fh);
                    return fail_shell(io, env, cx, e);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        close_opt_fh(vfs, &mut self.fh);
    }
}

pub(crate) enum TeeTask {
    Open {
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
        append: bool,
    },
    Run {
        fh: FileHandle,
        buf: [u8; 64],
        pos: u8,
        len: u8,
        eof: bool,
    },
}

pub(crate) fn build_tee(cmd: &ExpandedCommand) -> Result<TeeTask, &'static str> {
    let mut append = false;
    let mut arg_idx = 1usize;
    if let Some(first) = cmd.arg(1) {
        if first == "-a" {
            append = true;
            arg_idx = 2;
        } else if first.starts_with('-') {
            return Err("tee: unknown option\n");
        }
    }
    let Some(target) = cmd.arg(arg_idx) else {
        return Err("usage: tee [-a] <file>\n");
    };
    if target.starts_with('-') || cmd.argc() != arg_idx + 1 {
        return Err("usage: tee [-a] <file>\n");
    }
    let mut path = [0u8; MAX_PATH_LEN];
    let path_len = copy_path_into(&mut path, target)?;
    Ok(TeeTask::Open {
        path,
        path_len,
        append,
    })
}

impl TeeTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            match self {
                Self::Open {
                    path,
                    path_len,
                    append,
                } => {
                    let flags = if *append {
                        OpenFlags::WriteAppend
                    } else {
                        OpenFlags::WriteTruncate
                    };
                    let target = path_str(path, *path_len);
                    match env.vfs.open_with_flash(
                        env.env.cwd(),
                        target,
                        flags,
                        env.etc.as_deref_mut(),
                        env.dev.hal.flash_mut(),
                    ) {
                        Ok(fh) => {
                            *self = Self::Run {
                                fh,
                                buf: [0; 64],
                                pos: 0,
                                len: 0,
                                eof: false,
                            };
                        }
                        Err(e) => return fail_vfs(io, env, cx, e),
                    }
                }
                Self::Run {
                    fh,
                    buf,
                    pos,
                    len,
                    eof,
                } => {
                    if *pos < *len {
                        let slice = buf.get(usize::from(*pos)..usize::from(*len)).unwrap_or(&[]);
                        match io.poll_write(env, slice, cx) {
                            Poll::Ready(Ok(n)) => {
                                let written_slice = slice.get(..n).unwrap_or(&[]);
                                match env.vfs.poll_write(
                                    *fh,
                                    written_slice,
                                    env.etc.as_deref_mut(),
                                    env.dev,
                                    cx,
                                ) {
                                    Poll::Ready(Ok(_)) => {}
                                    Poll::Ready(Err(e)) => {
                                        let _ = env.vfs.close(*fh);
                                        return fail_vfs(io, env, cx, e);
                                    }
                                    Poll::Pending => return Poll::Pending,
                                }
                                *pos += n as u8;
                            }
                            Poll::Ready(Err(e)) => {
                                let _ = env.vfs.close(*fh);
                                return fail_shell(io, env, cx, e);
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                        continue;
                    }

                    if *eof {
                        let _ = env.vfs.close(*fh);
                        return Poll::Ready(0);
                    }

                    match io.poll_read(env, buf, cx) {
                        Poll::Ready(Ok(0)) => *eof = true,
                        Poll::Ready(Ok(n)) => {
                            *pos = 0;
                            *len = n as u8;
                        }
                        Poll::Ready(Err(e)) => {
                            let _ = env.vfs.close(*fh);
                            return fail_shell(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Run { fh, .. } = self {
            let _ = vfs.close(*fh);
        }
    }
}

pub(crate) struct HeadTask {
    lines_left: u16,
    path: [u8; MAX_PATH_LEN],
    path_len: u8,
    opened: bool,
    fh: Option<FileHandle>,
    buf: [u8; 64],
    pos: u8,
    len: u8,
    eof: bool,
}

pub(crate) fn build_head(cmd: &ExpandedCommand) -> Result<HeadTask, &'static str> {
    let (lines, file_arg) = parse_head_tail_args(cmd, "usage: head [-n N] [file]\n")?;
    let mut path = [0u8; MAX_PATH_LEN];
    let path_len = if let Some(p) = file_arg {
        copy_path_into(&mut path, p)?
    } else {
        0
    };
    Ok(HeadTask {
        lines_left: lines,
        path,
        path_len,
        opened: false,
        fh: None,
        buf: [0; 64],
        pos: 0,
        len: 0,
        eof: false,
    })
}

impl HeadTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        if !self.opened && self.path_len > 0 {
            self.opened = true;
            let p = path_str(&self.path, self.path_len);
            match env.vfs.open_with_flash(
                env.env.cwd(),
                p,
                OpenFlags::Read,
                env.etc.as_deref_mut(),
                env.dev.hal.flash_mut(),
            ) {
                Ok(fh) => self.fh = Some(fh),
                Err(e) => return fail_vfs(io, env, cx, e),
            }
        }
        if self.lines_left == 0 {
            close_opt_fh(env.vfs, &mut self.fh);
            return Poll::Ready(0);
        }

        loop {
            if self.pos < self.len {
                let rem = self
                    .buf
                    .get(usize::from(self.pos)..usize::from(self.len))
                    .unwrap_or(&[]);
                let mut take = 0usize;
                let mut hit_lines = self.lines_left;
                for &b in rem {
                    take += 1;
                    if b == b'\n' {
                        hit_lines -= 1;
                        if hit_lines == 0 {
                            break;
                        }
                    }
                }
                let out_slice = rem.get(..take).unwrap_or(&[]);
                match io.poll_write(env, out_slice, cx) {
                    Poll::Ready(Ok(n)) => {
                        let accepted = out_slice.get(..n).unwrap_or(&[]);
                        for &b in accepted {
                            if b == b'\n' {
                                self.lines_left -= 1;
                            }
                        }
                        self.pos += n as u8;
                        if self.lines_left == 0 {
                            close_opt_fh(env.vfs, &mut self.fh);
                            return Poll::Ready(0);
                        }
                    }
                    Poll::Ready(Err(e)) => {
                        close_opt_fh(env.vfs, &mut self.fh);
                        return fail_shell(io, env, cx, e);
                    }
                    Poll::Pending => return Poll::Pending,
                }
                continue;
            }

            if self.eof {
                close_opt_fh(env.vfs, &mut self.fh);
                return Poll::Ready(0);
            }

            match read_source_or_stdin(self.fh, io, env, &mut self.buf, cx) {
                Poll::Ready(Ok(0)) => self.eof = true,
                Poll::Ready(Ok(n)) => {
                    self.pos = 0;
                    self.len = n as u8;
                }
                Poll::Ready(Err(e)) => {
                    close_opt_fh(env.vfs, &mut self.fh);
                    return fail_shell(io, env, cx, e);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        close_opt_fh(vfs, &mut self.fh);
    }
}

pub(crate) enum TailTask {
    Open {
        lines: u16,
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
    },
    Read {
        fh: Option<FileHandle>,
        ring: [u8; TAIL_RING_LEN],
        head: u16,
        len: u16,
        lines: u16,
    },
    Write {
        ring: [u8; TAIL_RING_LEN],
        start: u16,
        total: u16,
        sent: u16,
    },
}

pub(crate) fn build_tail(cmd: &ExpandedCommand) -> Result<TailTask, &'static str> {
    let (lines, file_arg) = parse_head_tail_args(cmd, "usage: tail [-n N] [file]\n")?;
    let mut path = [0u8; MAX_PATH_LEN];
    let path_len = if let Some(p) = file_arg {
        copy_path_into(&mut path, p)?
    } else {
        0
    };
    Ok(TailTask::Open {
        lines,
        path,
        path_len,
    })
}

impl TailTask {
    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            match self {
                Self::Open {
                    lines,
                    path,
                    path_len,
                } => {
                    let fh = if *path_len > 0 {
                        let p = path_str(path, *path_len);
                        match env.vfs.open_with_flash(
                            env.env.cwd(),
                            p,
                            OpenFlags::Read,
                            env.etc.as_deref_mut(),
                            env.dev.hal.flash_mut(),
                        ) {
                            Ok(fh) => Some(fh),
                            Err(e) => return fail_vfs(io, env, cx, e),
                        }
                    } else {
                        None
                    };
                    *self = Self::Read {
                        fh,
                        ring: [0; TAIL_RING_LEN],
                        head: 0,
                        len: 0,
                        lines: *lines,
                    };
                }
                Self::Read {
                    fh,
                    ring,
                    head,
                    len,
                    lines,
                } => {
                    let mut tmp = [0u8; 48];
                    match read_source_or_stdin(*fh, io, env, &mut tmp, cx) {
                        Poll::Ready(Ok(0)) => {
                            close_opt_fh(env.vfs, fh);
                            let start = compute_tail_start(ring, *head, *len, *lines);
                            *self = Self::Write {
                                ring: *ring,
                                start: (*head + start) % (TAIL_RING_LEN as u16),
                                total: *len - start,
                                sent: 0,
                            };
                        }
                        Poll::Ready(Ok(n)) => {
                            let chunk = tmp.get(..n).unwrap_or(&[]);
                            push_tail_ring(ring, head, len, chunk);
                        }
                        Poll::Ready(Err(e)) => {
                            close_opt_fh(env.vfs, fh);
                            return fail_shell(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Self::Write {
                    ring,
                    start,
                    total,
                    sent,
                } => {
                    while *sent < *total {
                        let mut linear = [0u8; 64];
                        let rem = usize::from(*total - *sent).min(linear.len());
                        let phys = (usize::from(*start) + usize::from(*sent)) % TAIL_RING_LEN;
                        for (dst, &src) in linear
                            .iter_mut()
                            .zip(ring.iter().skip(phys).chain(ring.iter()))
                            .take(rem)
                        {
                            *dst = src;
                        }
                        let chunk = linear.get(..rem).unwrap_or(&[]);
                        match io.poll_write(env, chunk, cx) {
                            Poll::Ready(Ok(n)) => *sent += n as u16,
                            Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                    return Poll::Ready(0);
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Read { fh, .. } = self {
            close_opt_fh(vfs, fh);
        }
    }
}

fn push_tail_ring(ring: &mut [u8; TAIL_RING_LEN], head: &mut u16, len: &mut u16, bytes: &[u8]) {
    for &b in bytes {
        let idx = if usize::from(*len) < TAIL_RING_LEN {
            let pos = (usize::from(*head) + usize::from(*len)) % TAIL_RING_LEN;
            *len += 1;
            pos
        } else {
            let pos = usize::from(*head);
            *head = ((pos + 1) % TAIL_RING_LEN) as u16;
            pos
        };
        for (i, slot) in ring.iter_mut().enumerate() {
            if i == idx {
                *slot = b;
            }
        }
    }
}

fn compute_tail_start(ring: &[u8; TAIL_RING_LEN], head: u16, len: u16, lines: u16) -> u16 {
    if lines == 0 || len == 0 {
        return len;
    }
    let total = usize::from(len);
    let mut seen_nl = 0u16;
    let mut off = total;
    while off > 0 {
        off -= 1;
        let phys = (usize::from(head) + off) % TAIL_RING_LEN;
        let b = ring.get(phys).copied().unwrap_or(0);
        if b == b'\n' && off + 1 < total {
            seen_nl += 1;
            if seen_nl >= lines {
                return (off + 1) as u16;
            }
        }
    }
    0
}

fn parse_head_tail_args<'a>(
    cmd: &'a ExpandedCommand,
    usage: &'static str,
) -> Result<(u16, Option<&'a str>), &'static str> {
    let mut lines = 10u16;
    let mut idx = 1usize;
    if let Some(arg1) = cmd.arg(1) {
        if arg1 == "-n" {
            let Some(val_str) = cmd.arg(2) else {
                return Err(usage);
            };
            lines = parse_u16(val_str).map_err(|_| usage)?;
            idx = 3;
        } else if arg1.starts_with('-') {
            return Err(usage);
        }
    }
    let file_arg = cmd.arg(idx);
    if let Some(p) = file_arg {
        if p.starts_with('-') || cmd.argc() > idx + 1 {
            return Err(usage);
        }
    }
    Ok((lines, file_arg))
}

pub(crate) fn read_source_or_stdin<H: HalBundle>(
    fh: Option<FileHandle>,
    io: &mut StageIo,
    env: &mut ExecEnv<'_, '_, '_, H>,
    dst: &mut [u8],
    cx: &mut Context<'_>,
) -> Poll<Result<usize, pico_shell::ShellError>> {
    if let Some(file_h) = fh {
        env.vfs
            .poll_read(file_h, dst, env.etc.as_deref(), env.dev, cx)
            .map(|r| r.map_err(pico_shell::ShellError::Vfs))
    } else {
        io.poll_read(env, dst, cx)
    }
}

pub(crate) fn close_opt_fh(vfs: &mut Vfs, fh: &mut Option<FileHandle>) {
    if let Some(handle) = fh.take() {
        let _ = vfs.close(handle);
    }
}
