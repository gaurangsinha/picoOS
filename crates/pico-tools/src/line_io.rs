use core::task::{Context, Poll};

use pico_hal_traits::HalBundle;
use pico_shell::{ExecEnv, ShellError, StageIo};
use pico_vfs::{parse_u64, FileHandle, OpenFlags, Vfs, VfsError, MAX_PATH_LEN};

use crate::common::path_str;
use crate::stream_tools::{close_opt_fh, read_source_or_stdin};

pub(crate) const LINE_MAX: usize = 80;
pub(crate) const IN_CHUNK: usize = 32;

pub(crate) enum LineEvent {
    Line { len: u8, had_nl: bool },
    Eof,
}

/// Incremental non-allocating line reader over stdin or an open VFS file.
pub(crate) struct LineReader {
    fh: Option<FileHandle>,
    in_buf: [u8; IN_CHUNK],
    in_pos: u8,
    in_len: u8,
    line: [u8; LINE_MAX],
    line_len: u8,
    line_done: bool,
    eof: bool,
}

impl LineReader {
    pub(crate) const fn new(fh: Option<FileHandle>) -> Self {
        Self {
            fh,
            in_buf: [0; IN_CHUNK],
            in_pos: 0,
            in_len: 0,
            line: [0; LINE_MAX],
            line_len: 0,
            line_done: false,
            eof: false,
        }
    }

    pub(crate) fn line_slice(&self, len: u8) -> &[u8] {
        self.line.get(..usize::from(len)).unwrap_or(&[])
    }

    pub(crate) fn line_slice_range(&self, start: u8, end: u8) -> &[u8] {
        self.line
            .get(usize::from(start)..usize::from(end))
            .unwrap_or(&[])
    }

    pub(crate) fn is_eof(&self) -> bool {
        self.eof
    }

    pub(crate) fn close(&mut self, vfs: &mut Vfs) {
        close_opt_fh(vfs, &mut self.fh);
    }

    pub(crate) fn poll_line<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<LineEvent, ShellError>> {
        if self.line_done {
            self.line_len = 0;
            self.line_done = false;
        }
        loop {
            while self.in_pos < self.in_len {
                let b = self
                    .in_buf
                    .get(usize::from(self.in_pos))
                    .copied()
                    .unwrap_or(0);
                self.in_pos += 1;
                if b == b'\n' {
                    self.line_done = true;
                    return Poll::Ready(Ok(LineEvent::Line {
                        len: self.line_len,
                        had_nl: true,
                    }));
                }
                let dst_idx = usize::from(self.line_len);
                for (i, slot) in self.line.iter_mut().enumerate() {
                    if i == dst_idx {
                        *slot = b;
                    }
                }
                self.line_len += 1;
                if usize::from(self.line_len) == LINE_MAX {
                    self.line_done = true;
                    return Poll::Ready(Ok(LineEvent::Line {
                        len: self.line_len,
                        had_nl: false,
                    }));
                }
            }

            if self.eof {
                if self.line_len > 0 {
                    let len = self.line_len;
                    self.line_done = true;
                    return Poll::Ready(Ok(LineEvent::Line { len, had_nl: false }));
                }
                return Poll::Ready(Ok(LineEvent::Eof));
            }

            match read_source_or_stdin(self.fh, io, env, &mut self.in_buf, cx) {
                Poll::Ready(Ok(0)) => {
                    self.eof = true;
                    self.close(env.vfs);
                }
                Poll::Ready(Ok(n)) => {
                    self.in_pos = 0;
                    self.in_len = n as u8;
                }
                Poll::Ready(Err(e)) => {
                    self.close(env.vfs);
                    return Poll::Ready(Err(e));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

pub(crate) fn copy_into_line_buf(dst: &mut [u8; LINE_MAX], src: &[u8]) {
    for (slot, &b) in dst.iter_mut().zip(src.iter()) {
        *slot = b;
    }
}

/// Writes `body` followed by an optional `\n` incrementally via `io.poll_write`.
pub(crate) fn write_line_step<H: HalBundle>(
    io: &mut StageIo,
    env: &mut ExecEnv<'_, '_, '_, H>,
    body: &[u8],
    had_nl: bool,
    pos: &mut u8,
    cx: &mut Context<'_>,
) -> Poll<Result<(), ShellError>> {
    loop {
        let p = usize::from(*pos);
        let slice = if p < body.len() {
            body.get(p..).unwrap_or(&[])
        } else if had_nl && p == body.len() {
            b"\n"
        } else {
            return Poll::Ready(Ok(()));
        };
        match io.poll_write(env, slice, cx) {
            Poll::Ready(Ok(n)) => *pos += n as u8,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Pending => return Poll::Pending,
        }
    }
}

pub(crate) fn open_readonly_with_flash<H: HalBundle>(
    env: &mut ExecEnv<'_, '_, '_, H>,
    path: &[u8; MAX_PATH_LEN],
    path_len: u8,
) -> Result<FileHandle, VfsError> {
    let target = path_str(path, path_len);
    let (vfs, dev) = (&mut *env.vfs, &mut *env.dev);
    vfs.open_with_flash(
        env.env.cwd(),
        target,
        OpenFlags::Read,
        env.etc.as_deref_mut(),
        dev.hal.flash_mut(),
    )
}

/// Parses a non-zero millisecond duration (`"50"` or `"50ms"`) into microseconds.
pub(crate) fn parse_ms_arg(arg: &str, usage: &'static str) -> Result<u64, &'static str> {
    let trimmed = arg.trim();
    let ms_str = trimmed.strip_suffix("ms").unwrap_or(trimmed);
    let ms = parse_u64(ms_str).map_err(|_| usage)?;
    if ms == 0 {
        return Err(usage);
    }
    ms.checked_mul(1_000).ok_or(usage)
}

/// Parses an ASCII-trimmed signed decimal integer.
pub(crate) fn parse_i64_bytes(raw: &[u8]) -> Option<i64> {
    let trimmed = raw.trim_ascii();
    let (neg, digits) = if let Some(rest) = trimmed.strip_prefix(b"-") {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix(b"+") {
        (false, rest)
    } else {
        (false, trimmed)
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc = 0i64;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        let d = i64::from(b - b'0');
        acc = acc.checked_mul(10)?;
        acc = if neg {
            acc.checked_sub(d)?
        } else {
            acc.checked_add(d)?
        };
    }
    Some(acc)
}
