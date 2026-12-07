use core::task::{Context, Poll};

use pico_hal_traits::HalBundle;
use pico_shell::{ExecEnv, ExpandedCommand, StageIo};
use pico_vfs::{parse_u16, FileHandle, Vfs, MAX_PATH_LEN};

use crate::common::{
    copy_path_into, fail_shell, fail_vfs, push_bytes, push_u64_dec, write_slice_step,
};
use crate::line_io::{open_readonly_with_flash, write_line_step, LineEvent, LineReader, LINE_MAX};
use crate::stream_tools::{close_opt_fh, read_source_or_stdin};

const GREP_PAT_MAX: usize = 48;
const MAX_TR_SET: usize = 64;

fn copy_pat(dst: &mut [u8; GREP_PAT_MAX], src: &str) -> Result<u8, &'static str> {
    let bytes = src.as_bytes();
    if bytes.len() > GREP_PAT_MAX {
        return Err("grep: pattern too long\n");
    }
    for (slot, &b) in dst.iter_mut().zip(bytes.iter()) {
        *slot = b;
    }
    Ok(bytes.len() as u8)
}

fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    for w in haystack.windows(needle.len()) {
        if w == needle {
            return true;
        }
    }
    false
}

pub(crate) enum GrepTask {
    Open {
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
        pat: [u8; GREP_PAT_MAX],
        pat_len: u8,
        invert: bool,
    },
    Run {
        reader: LineReader,
        pat: [u8; GREP_PAT_MAX],
        pat_len: u8,
        invert: bool,
        matched: bool,
        writing: bool,
        out_len: u8,
        out_nl: bool,
        out_pos: u8,
    },
}

pub(crate) fn build_grep(cmd: &ExpandedCommand) -> Result<GrepTask, &'static str> {
    let usage = "usage: grep [-v] <pattern> [file]\n";
    let (invert, pat_idx) = match cmd.arg(1) {
        Some("-v") => (true, 2usize),
        Some(a) if a.starts_with('-') => return Err(usage),
        _ => (false, 1usize),
    };
    let Some(pat_arg) = cmd.arg(pat_idx) else {
        return Err(usage);
    };
    if cmd.argc() > pat_idx + 2 {
        return Err(usage);
    }
    let mut pat = [0u8; GREP_PAT_MAX];
    let pat_len = copy_pat(&mut pat, pat_arg)?;
    if let Some(file_arg) = cmd.arg(pat_idx + 1) {
        if file_arg.starts_with('-') {
            return Err(usage);
        }
        let mut path = [0u8; MAX_PATH_LEN];
        let path_len = copy_path_into(&mut path, file_arg)?;
        return Ok(GrepTask::Open {
            path,
            path_len,
            pat,
            pat_len,
            invert,
        });
    }
    Ok(GrepTask::Run {
        reader: LineReader::new(None),
        pat,
        pat_len,
        invert,
        matched: false,
        writing: false,
        out_len: 0,
        out_nl: false,
        out_pos: 0,
    })
}

impl GrepTask {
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
                    pat,
                    pat_len,
                    invert,
                } => {
                    let fh = match open_readonly_with_flash(env, path, *path_len) {
                        Ok(fh) => fh,
                        Err(e) => return fail_vfs(io, env, cx, e),
                    };
                    *self = Self::Run {
                        reader: LineReader::new(Some(fh)),
                        pat: *pat,
                        pat_len: *pat_len,
                        invert: *invert,
                        matched: false,
                        writing: false,
                        out_len: 0,
                        out_nl: false,
                        out_pos: 0,
                    };
                }
                Self::Run {
                    reader,
                    pat,
                    pat_len,
                    invert,
                    matched,
                    writing,
                    out_len,
                    out_nl,
                    out_pos,
                } => {
                    if *writing {
                        let body = reader.line_slice(*out_len);
                        match write_line_step(io, env, body, *out_nl, out_pos, cx) {
                            Poll::Ready(Ok(())) => *writing = false,
                            Poll::Ready(Err(e)) => {
                                reader.close(env.vfs);
                                return fail_shell(io, env, cx, e);
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                    match reader.poll_line(io, env, cx) {
                        Poll::Ready(Ok(LineEvent::Line { len, had_nl })) => {
                            let pat_slice = pat.get(..usize::from(*pat_len)).unwrap_or(&[]);
                            let hit = bytes_contains(reader.line_slice(len), pat_slice);
                            if hit ^ *invert {
                                *matched = true;
                                *writing = true;
                                *out_len = len;
                                *out_nl = had_nl;
                                *out_pos = 0;
                            }
                        }
                        Poll::Ready(Ok(LineEvent::Eof)) => {
                            return Poll::Ready(u8::from(!*matched));
                        }
                        Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Run { reader, .. } = self {
            reader.close(vfs);
        }
    }
}

pub(crate) enum CutTask {
    Open {
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
        delim: u8,
        field: u16,
    },
    Run {
        reader: LineReader,
        delim: u8,
        field: u16,
        writing: bool,
        start: u8,
        end: u8,
        out_nl: bool,
        out_pos: u8,
    },
}

pub(crate) fn build_cut(cmd: &ExpandedCommand) -> Result<CutTask, &'static str> {
    let usage = "usage: cut [-d C] -f N [file]\n";
    let mut delim = b'\t';
    let mut field = 0u16;
    let mut idx = 1usize;
    while let Some(arg) = cmd.arg(idx) {
        if !arg.starts_with('-') {
            break;
        }
        if arg == "-d" {
            let Some(d_arg) = cmd.arg(idx + 1) else {
                return Err(usage);
            };
            let [b] = d_arg.as_bytes() else {
                return Err("cut: bad delimiter\n");
            };
            delim = *b;
            idx += 2;
        } else if arg == "-f" {
            let Some(f_arg) = cmd.arg(idx + 1) else {
                return Err(usage);
            };
            let parsed = parse_u16(f_arg).map_err(|_| usage)?;
            if parsed == 0 {
                return Err(usage);
            }
            field = parsed;
            idx += 2;
        } else {
            return Err(usage);
        }
    }
    if field == 0 {
        return Err(usage);
    }
    if cmd.argc() > idx + 1 {
        return Err(usage);
    }
    if let Some(file_arg) = cmd.arg(idx) {
        let mut path = [0u8; MAX_PATH_LEN];
        let path_len = copy_path_into(&mut path, file_arg)?;
        return Ok(CutTask::Open {
            path,
            path_len,
            delim,
            field,
        });
    }
    Ok(CutTask::Run {
        reader: LineReader::new(None),
        delim,
        field,
        writing: false,
        start: 0,
        end: 0,
        out_nl: false,
        out_pos: 0,
    })
}

fn find_cut_range(line: &[u8], delim: u8, field: u16) -> (u8, u8) {
    let mut cur_field = 1u16;
    let mut start = 0usize;
    let mut saw_delim = false;
    for (idx, &b) in line.iter().enumerate() {
        if b == delim {
            saw_delim = true;
            if cur_field == field {
                return (start as u8, idx as u8);
            }
            cur_field += 1;
            start = idx + 1;
        }
    }
    if !saw_delim || cur_field == field {
        return (start as u8, line.len() as u8);
    }
    (0, 0)
}

impl CutTask {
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
                    delim,
                    field,
                } => {
                    let fh = match open_readonly_with_flash(env, path, *path_len) {
                        Ok(fh) => fh,
                        Err(e) => return fail_vfs(io, env, cx, e),
                    };
                    *self = Self::Run {
                        reader: LineReader::new(Some(fh)),
                        delim: *delim,
                        field: *field,
                        writing: false,
                        start: 0,
                        end: 0,
                        out_nl: false,
                        out_pos: 0,
                    };
                }
                Self::Run {
                    reader,
                    delim,
                    field,
                    writing,
                    start,
                    end,
                    out_nl,
                    out_pos,
                } => {
                    if *writing {
                        let body = reader.line_slice_range(*start, *end);
                        match write_line_step(io, env, body, *out_nl, out_pos, cx) {
                            Poll::Ready(Ok(())) => *writing = false,
                            Poll::Ready(Err(e)) => {
                                reader.close(env.vfs);
                                return fail_shell(io, env, cx, e);
                            }
                            Poll::Pending => return Poll::Pending,
                        }
                    }
                    match reader.poll_line(io, env, cx) {
                        Poll::Ready(Ok(LineEvent::Line { len, had_nl })) => {
                            let (s, e) = find_cut_range(reader.line_slice(len), *delim, *field);
                            *start = s;
                            *end = e;
                            *out_nl = had_nl;
                            *out_pos = 0;
                            *writing = true;
                        }
                        Poll::Ready(Ok(LineEvent::Eof)) => return Poll::Ready(0),
                        Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Run { reader, .. } = self {
            reader.close(vfs);
        }
    }
}

pub(crate) struct TrTask {
    delete: bool,
    set1: [u8; MAX_TR_SET],
    set1_len: u8,
    set2: [u8; MAX_TR_SET],
    set2_len: u8,
    out_buf: [u8; LINE_MAX / 2],
    out_pos: u8,
    out_len: u8,
    eof: bool,
}

fn push_tr_byte(out: &mut [u8; MAX_TR_SET], len: &mut usize, b: u8) -> Result<(), &'static str> {
    if *len >= MAX_TR_SET {
        return Err("tr: set too long\n");
    }
    for (idx, slot) in out.iter_mut().enumerate() {
        if idx == *len {
            *slot = b;
        }
    }
    *len += 1;
    Ok(())
}

fn expand_tr_set(spec: &str, out: &mut [u8; MAX_TR_SET]) -> Result<u8, &'static str> {
    let bytes = spec.as_bytes();
    let mut i = 0usize;
    let mut len = 0usize;
    while let Some(&first) = bytes.get(i) {
        let is_dash = bytes.get(i + 1).copied() == Some(b'-');
        if is_dash {
            if let Some(&end) = bytes.get(i + 2) {
                if first > end {
                    return Err("tr: reversed range\n");
                }
                for b in first..=end {
                    push_tr_byte(out, &mut len, b)?;
                }
                i += 3;
                continue;
            }
        }
        push_tr_byte(out, &mut len, first)?;
        i += 1;
    }
    if len == 0 {
        return Err("tr: empty set\n");
    }
    Ok(len as u8)
}

pub(crate) fn build_tr(cmd: &ExpandedCommand) -> Result<TrTask, &'static str> {
    let usage = "usage: tr [-d] <set1> [set2]\n";
    let (delete, s1_idx) = match cmd.arg(1) {
        Some("-d") => (true, 2usize),
        Some(a) if a.starts_with('-') => return Err(usage),
        _ => (false, 1usize),
    };
    if cmd.argc() != 3 {
        return Err(usage);
    }
    let s1_str = cmd.arg(s1_idx).unwrap_or("");
    let mut set1 = [0u8; MAX_TR_SET];
    let set1_len = expand_tr_set(s1_str, &mut set1)?;
    let mut set2 = [0u8; MAX_TR_SET];
    let set2_len = if delete {
        0
    } else {
        let s2_str = cmd.arg(2).unwrap_or("");
        expand_tr_set(s2_str, &mut set2)?
    };
    Ok(TrTask {
        delete,
        set1,
        set1_len,
        set2,
        set2_len,
        out_buf: [0; LINE_MAX / 2],
        out_pos: 0,
        out_len: 0,
        eof: false,
    })
}

impl TrTask {
    fn map_byte(&self, b: u8) -> Option<u8> {
        let s1 = self.set1.get(..usize::from(self.set1_len)).unwrap_or(&[]);
        let mut found = None;
        for (i, &c) in s1.iter().enumerate() {
            if c == b {
                found = Some(i);
            }
        }
        let Some(idx) = found else {
            return Some(b);
        };
        if self.delete {
            return None;
        }
        let s2 = self.set2.get(..usize::from(self.set2_len)).unwrap_or(&[]);
        let clamped = idx.min(s2.len() - 1);
        s2.get(clamped).copied()
    }

    fn transform_chunk(&mut self, input: &[u8]) {
        let mut len = 0usize;
        for &b in input {
            if let Some(out_b) = self.map_byte(b) {
                for (i, slot) in self.out_buf.iter_mut().enumerate() {
                    if i == len {
                        *slot = out_b;
                    }
                }
                len += 1;
            }
        }
        self.out_pos = 0;
        self.out_len = len as u8;
    }

    pub(crate) fn poll_step<H: HalBundle>(
        &mut self,
        io: &mut StageIo,
        env: &mut ExecEnv<'_, '_, '_, H>,
        cx: &mut Context<'_>,
    ) -> Poll<u8> {
        loop {
            if self.out_pos < self.out_len {
                let slice = self
                    .out_buf
                    .get(usize::from(self.out_pos)..usize::from(self.out_len))
                    .unwrap_or(&[]);
                match io.poll_write(env, slice, cx) {
                    Poll::Ready(Ok(n)) => self.out_pos += n as u8,
                    Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                    Poll::Pending => return Poll::Pending,
                }
                continue;
            }
            if self.eof {
                return Poll::Ready(0);
            }
            let mut in_buf = [0u8; LINE_MAX / 2];
            match io.poll_read(env, &mut in_buf, cx) {
                Poll::Ready(Ok(0)) => self.eof = true,
                Poll::Ready(Ok(n)) => {
                    let chunk = in_buf.get(..n).unwrap_or(&[]);
                    self.transform_chunk(chunk);
                }
                Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

pub(crate) enum WcTask {
    Open {
        path: [u8; MAX_PATH_LEN],
        path_len: u8,
        show_l: bool,
        show_w: bool,
        show_c: bool,
    },
    Count {
        fh: Option<FileHandle>,
        show_l: bool,
        show_w: bool,
        show_c: bool,
        in_word: bool,
        lines: u64,
        words: u64,
        bytes: u64,
    },
    Write {
        out: [u8; 64],
        len: u16,
        pos: u16,
    },
}

pub(crate) fn build_wc(cmd: &ExpandedCommand) -> Result<WcTask, &'static str> {
    let usage = "usage: wc [-l] [-w] [-c] [file]\n";
    let mut show_l = false;
    let mut show_w = false;
    let mut show_c = false;
    let mut idx = 1usize;
    while let Some(arg) = cmd.arg(idx) {
        if !arg.starts_with('-') {
            break;
        }
        let flags = arg.as_bytes().get(1..).unwrap_or(&[]);
        if flags.is_empty() {
            return Err(usage);
        }
        for &f in flags {
            match f {
                b'l' => show_l = true,
                b'w' => show_w = true,
                b'c' => show_c = true,
                _ => return Err(usage),
            }
        }
        idx += 1;
    }
    let no_lw = !show_l && !show_w;
    if no_lw && !show_c {
        show_l = true;
        show_w = true;
        show_c = true;
    }
    if cmd.argc() > idx + 1 {
        return Err(usage);
    }
    if let Some(file_arg) = cmd.arg(idx) {
        let mut path = [0u8; MAX_PATH_LEN];
        let path_len = copy_path_into(&mut path, file_arg)?;
        return Ok(WcTask::Open {
            path,
            path_len,
            show_l,
            show_w,
            show_c,
        });
    }
    Ok(WcTask::Count {
        fh: None,
        show_l,
        show_w,
        show_c,
        in_word: false,
        lines: 0,
        words: 0,
        bytes: 0,
    })
}

fn format_wc_counts(
    out: &mut [u8; 64],
    show_l: bool,
    show_w: bool,
    show_c: bool,
    lines: u64,
    words: u64,
    bytes: u64,
) -> u16 {
    let mut len = 0usize;
    let mut need_sp = false;
    for (show, val) in [(show_l, lines), (show_w, words), (show_c, bytes)] {
        if show {
            if need_sp {
                push_bytes(out, &mut len, b" ");
            }
            push_u64_dec(out, &mut len, val);
            need_sp = true;
        }
    }
    push_bytes(out, &mut len, b"\n");
    len as u16
}

impl WcTask {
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
                    show_l,
                    show_w,
                    show_c,
                } => {
                    let fh = match open_readonly_with_flash(env, path, *path_len) {
                        Ok(fh) => fh,
                        Err(e) => return fail_vfs(io, env, cx, e),
                    };
                    *self = Self::Count {
                        fh: Some(fh),
                        show_l: *show_l,
                        show_w: *show_w,
                        show_c: *show_c,
                        in_word: false,
                        lines: 0,
                        words: 0,
                        bytes: 0,
                    };
                }
                Self::Count {
                    fh,
                    show_l,
                    show_w,
                    show_c,
                    in_word,
                    lines,
                    words,
                    bytes,
                } => {
                    let mut buf = [0u8; 48];
                    match read_source_or_stdin(*fh, io, env, &mut buf, cx) {
                        Poll::Ready(Ok(0)) => {
                            close_opt_fh(env.vfs, fh);
                            let mut out = [0u8; 64];
                            let len = format_wc_counts(
                                &mut out, *show_l, *show_w, *show_c, *lines, *words, *bytes,
                            );
                            *self = Self::Write { out, len, pos: 0 };
                        }
                        Poll::Ready(Ok(n)) => {
                            *bytes += n as u64;
                            let chunk = buf.get(..n).unwrap_or(&[]);
                            for &b in chunk {
                                if b == b'\n' {
                                    *lines += 1;
                                }
                                if b.is_ascii_whitespace() {
                                    *in_word = false;
                                } else if !*in_word {
                                    *words += 1;
                                    *in_word = true;
                                }
                            }
                        }
                        Poll::Ready(Err(e)) => {
                            close_opt_fh(env.vfs, fh);
                            return fail_shell(io, env, cx, e);
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Self::Write { out, len, pos } => {
                    return write_slice_step(io, env, out, usize::from(*len), pos, cx);
                }
            }
        }
    }

    pub(crate) fn on_cancel(&mut self, vfs: &mut Vfs) {
        if let Self::Count { fh, .. } = self {
            close_opt_fh(vfs, fh);
        }
    }
}
