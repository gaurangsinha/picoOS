use core::task::{Context, Poll};

use pico_hal_traits::HalBundle;
use pico_vfs::{DevContext, FileHandle, MountFs, Vfs, VfsError};

use crate::ast::MAX_LINE_LEN;

const DIAG_BUF_LEN: usize = 96;

pub(crate) enum ScriptLine {
    Line { len: usize, line_num: u16 },
    Overflow(u16),
    Eof,
}

/// Non-allocating streaming script reader and diagnostic buffer for `sh` / `/etc/init.sh`.
pub(crate) struct ScriptState {
    fh: FileHandle,
    in_buf: [u8; 64],
    in_pos: usize,
    in_len: usize,
    line_buf: [u8; MAX_LINE_LEN],
    line_len: usize,
    line_overflow: bool,
    reset_line: bool,
    line_num: u16,
    pub(crate) cur_line: u16,
    eof: bool,
    pub(crate) last_status: u8,
    pub(crate) had_error: bool,
    diag: [u8; DIAG_BUF_LEN],
    diag_len: usize,
    diag_pos: usize,
}

impl ScriptState {
    pub(crate) const fn new(fh: FileHandle) -> Self {
        Self {
            fh,
            in_buf: [0; 64],
            in_pos: 0,
            in_len: 0,
            line_buf: [0; MAX_LINE_LEN],
            line_len: 0,
            line_overflow: false,
            reset_line: false,
            line_num: 0,
            cur_line: 1,
            eof: false,
            last_status: 0,
            had_error: false,
            diag: [0; DIAG_BUF_LEN],
            diag_len: 0,
            diag_pos: 0,
        }
    }

    pub(crate) fn close(self, vfs: &mut Vfs) {
        let _ = vfs.close(self.fh);
    }

    pub(crate) fn line_str(&self, len: usize) -> &str {
        let slice = self.line_buf.get(..len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    pub(crate) fn has_diag(&self) -> bool {
        self.diag_pos < self.diag_len
    }

    pub(crate) fn diag_pending(&self) -> &[u8] {
        self.diag.get(self.diag_pos..self.diag_len).unwrap_or(&[])
    }

    pub(crate) fn advance_diag(&mut self, written: usize) {
        self.diag_pos += written;
    }

    pub(crate) fn record_exit_status(&mut self, code: u8) {
        self.last_status = code;
        if code != 0 {
            self.had_error = true;
        }
    }

    pub(crate) fn record_line_error(&mut self, msg: &str) {
        self.diag_pos = 0;
        self.diag_len = 0;
        push_diag_bytes(&mut self.diag, &mut self.diag_len, b"sh: line ");
        push_diag_u16_nonzero(&mut self.diag, &mut self.diag_len, self.cur_line);
        push_diag_bytes(&mut self.diag, &mut self.diag_len, b": ");
        push_diag_bytes(&mut self.diag, &mut self.diag_len, msg.as_bytes());
        push_diag_bytes(&mut self.diag, &mut self.diag_len, b"\n");
    }

    pub(crate) fn poll_next_line<H: HalBundle>(
        &mut self,
        vfs: &mut Vfs,
        etc: Option<&dyn MountFs>,
        dev: &mut DevContext<'_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<ScriptLine, VfsError>> {
        if self.reset_line {
            self.line_len = 0;
            self.line_overflow = false;
            self.reset_line = false;
        }
        loop {
            while self.in_pos < self.in_len {
                let b = self.in_buf.get(self.in_pos).copied().unwrap_or(0);
                self.in_pos += 1;
                if b == b'\n' {
                    return Poll::Ready(Ok(self.finish_line()));
                }
                if !self.line_overflow {
                    if self.line_len < MAX_LINE_LEN {
                        let target = self.line_len;
                        for (i, slot) in self.line_buf.iter_mut().enumerate() {
                            if i == target {
                                *slot = b;
                            }
                        }
                        self.line_len += 1;
                    } else {
                        self.line_overflow = true;
                    }
                }
            }

            if self.eof {
                if self.line_len > 0 {
                    return Poll::Ready(Ok(self.finish_line()));
                }
                return Poll::Ready(Ok(ScriptLine::Eof));
            }

            match vfs.poll_read(self.fh, &mut self.in_buf, etc, dev, cx) {
                Poll::Ready(Ok(0)) => self.eof = true,
                Poll::Ready(Ok(n)) => {
                    self.in_pos = 0;
                    self.in_len = n;
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn finish_line(&mut self) -> ScriptLine {
        self.line_num = self.line_num.saturating_add(1);
        self.reset_line = true;
        if self.line_overflow {
            ScriptLine::Overflow(self.line_num)
        } else {
            ScriptLine::Line {
                len: self.line_len,
                line_num: self.line_num,
            }
        }
    }
}

fn push_diag_bytes(buf: &mut [u8; DIAG_BUF_LEN], len: &mut usize, src: &[u8]) {
    let free = DIAG_BUF_LEN - *len;
    let take = src.len().min(free);
    for (dst, &b) in buf.iter_mut().skip(*len).zip(src.iter()).take(take) {
        *dst = b;
    }
    *len += take;
}

fn push_diag_u16_nonzero(buf: &mut [u8; DIAG_BUF_LEN], len: &mut usize, mut val: u16) {
    let mut rev = [0u8; 5];
    let mut rlen = 0usize;
    while val > 0 {
        let d = (val % 10) as u8 + b'0';
        for (i, slot) in rev.iter_mut().enumerate() {
            if i == rlen {
                *slot = d;
            }
        }
        rlen += 1;
        val /= 10;
    }
    for i in 0..rlen {
        let idx = rlen - 1 - i;
        let mut ch = [b'0'; 1];
        for (j, &r) in rev.iter().enumerate() {
            if j == idx {
                ch = [r];
            }
        }
        push_diag_bytes(buf, len, &ch);
    }
}
