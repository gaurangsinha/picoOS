use core::task::{Context, Poll, Waker};

use pico_hal_traits::ConsoleIo;
use pico_shell::{OutputSink, ShellError, MAX_LINE_LEN};

/// Fixed interactive shell prompt emitted after boot and command completion.
pub const PROMPT: &[u8] = b"pico> ";

/// Number of recent non-empty command lines kept in VT100 history.
pub const HISTORY_CAP: usize = 8;

/// TX ring-buffer size in bytes for outgoing VT100 terminal bytes.
pub const TX_RING_CAP: usize = 1024;

/// High-level event decoded by [`VirtualTty::feed_byte`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtyEvent {
    None,
    SubmitLine,
    CtrlC,
    CtrlD,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EscState {
    Normal,
    Esc,
    Bracket,
}

#[derive(Clone, Copy)]
struct HistorySlot {
    buf: [u8; MAX_LINE_LEN],
    len: usize,
}

/// Non-blocking VT100 line discipline, command history ring, and buffered TX stream.
pub struct VirtualTty {
    edit_buf: [u8; MAX_LINE_LEN],
    edit_len: usize,
    esc: EscState,
    last_was_cr: bool,
    history: [HistorySlot; HISTORY_CAP],
    hist_head: usize,
    hist_count: usize,
    hist_cursor: Option<usize>,
    tx_buf: [u8; TX_RING_CAP],
    tx_head: usize,
    tx_len: usize,
    write_waker: Option<Waker>,
    prompt_pending: bool,
}

impl Default for VirtualTty {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualTty {
    /// Creates a new VT100 line discipline ready to emit the initial `pico> ` prompt.
    pub const fn new() -> Self {
        Self {
            edit_buf: [0; MAX_LINE_LEN],
            edit_len: 0,
            esc: EscState::Normal,
            last_was_cr: false,
            history: [HistorySlot {
                buf: [0; MAX_LINE_LEN],
                len: 0,
            }; HISTORY_CAP],
            hist_head: 0,
            hist_count: 0,
            hist_cursor: None,
            tx_buf: [0; TX_RING_CAP],
            tx_head: 0,
            tx_len: 0,
            write_waker: None,
            prompt_pending: true,
        }
    }

    /// Returns the number of bytes currently queued in the TX ring buffer.
    pub fn tx_pending(&self) -> usize {
        self.tx_len
    }

    /// Returns the current unsubmitted edit line as UTF-8 `&str`.
    pub fn edit_str(&self) -> &str {
        let slice = self.edit_buf.get(..self.edit_len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("")
    }

    /// Requests printing a fresh `pico> ` prompt before the next console flush.
    pub fn request_prompt(&mut self) {
        self.prompt_pending = true;
    }

    /// Emits `pico> ` into the TX ring buffer if a prompt is pending and fits.
    pub fn emit_pending_prompt(&mut self) {
        if self.prompt_pending && self.free_space() >= PROMPT.len() {
            self.push_tx_bytes(PROMPT);
            self.prompt_pending = false;
        }
    }

    /// Queues an ASCII diagnostic text line ending with `\n` -> `\r\n`.
    pub fn write_str_crlf(&mut self, msg: &str) {
        for &b in msg.as_bytes() {
            if b == b'\n' {
                self.push_tx_byte(b'\r');
            }
            self.push_tx_byte(b);
        }
    }

    /// Feeds one incoming byte from `/dev/console/usb0` (or Telnet/WS) into the line editor.
    pub fn feed_byte(&mut self, byte: u8, shell_busy: bool) -> TtyEvent {
        if byte == 0x03 {
            self.esc = EscState::Normal;
            self.last_was_cr = false;
            self.edit_len = 0;
            self.hist_cursor = None;
            self.push_tx_bytes(b"^C\r\n");
            return TtyEvent::CtrlC;
        }

        if shell_busy {
            return TtyEvent::None;
        }

        if byte == 0x04 {
            self.last_was_cr = false;
            if self.edit_len == 0 {
                self.push_tx_bytes(b"\r\n");
                return TtyEvent::CtrlD;
            }
            return TtyEvent::None;
        }

        match self.esc {
            EscState::Esc => {
                self.esc = if byte == b'[' {
                    EscState::Bracket
                } else {
                    EscState::Normal
                };
                return TtyEvent::None;
            }
            EscState::Bracket => {
                self.esc = EscState::Normal;
                if byte == b'A' {
                    self.history_up();
                } else if byte == b'B' {
                    self.history_down();
                }
                return TtyEvent::None;
            }
            EscState::Normal => {}
        }

        if byte == 0x1B {
            self.last_was_cr = false;
            self.esc = EscState::Esc;
            return TtyEvent::None;
        }

        if byte == b'\r' {
            self.last_was_cr = true;
            self.push_tx_bytes(b"\r\n");
            return TtyEvent::SubmitLine;
        }
        if byte == b'\n' {
            if self.last_was_cr {
                self.last_was_cr = false;
                return TtyEvent::None;
            }
            self.push_tx_bytes(b"\r\n");
            return TtyEvent::SubmitLine;
        }
        self.last_was_cr = false;

        if byte == 0x08 || byte == 0x7F {
            if self.edit_len > 0 {
                self.edit_len -= 1;
                self.push_tx_bytes(b"\x08 \x08");
            }
            return TtyEvent::None;
        }

        if (0x20..=0x7E).contains(&byte) && self.edit_len < MAX_LINE_LEN {
            for (idx, slot) in self.edit_buf.iter_mut().enumerate() {
                if idx == self.edit_len {
                    *slot = byte;
                }
            }
            self.edit_len += 1;
            self.push_tx_byte(byte);
        }

        TtyEvent::None
    }

    /// Commits the current edit buffer to `out` (and history if non-empty) and clears the editor.
    pub fn take_submitted_line(&mut self, out: &mut [u8; MAX_LINE_LEN]) -> usize {
        let len = self.edit_len;
        for (dst, &src) in out.iter_mut().zip(self.edit_buf.iter()).take(len) {
            *dst = src;
        }
        let line_slice = out.get(..len).unwrap_or(&[]);
        if !line_slice.iter().all(u8::is_ascii_whitespace) {
            self.push_history(line_slice);
        }
        self.edit_len = 0;
        self.hist_cursor = None;
        len
    }

    /// Drains queued TX bytes into `console`, waking any parked writer if space opens.
    ///
    /// Returns `(bytes_flushed, still_pending)`.
    pub fn flush_to_console<C: ConsoleIo>(
        &mut self,
        console: &mut C,
        cx: &mut Context<'_>,
    ) -> (usize, bool) {
        let mut total = 0usize;
        let mut blocked = false;
        while self.tx_len > 0 {
            let tail_contig = TX_RING_CAP - self.tx_head;
            let count = self.tx_len.min(tail_contig);
            let slice = self
                .tx_buf
                .get(self.tx_head..self.tx_head + count)
                .unwrap_or(&[]);
            match console.poll_write(slice, cx) {
                Poll::Ready(Ok(0)) | Poll::Pending => {
                    blocked = true;
                    break;
                }
                Poll::Ready(Ok(n)) => {
                    self.tx_head = (self.tx_head + n) % TX_RING_CAP;
                    self.tx_len -= n;
                    total += n;
                }
                Poll::Ready(Err(_)) => {
                    self.tx_head = (self.tx_head + count) % TX_RING_CAP;
                    self.tx_len -= count;
                }
            }
        }
        if self.tx_len == 0 {
            let _ = console.poll_flush(cx);
        }
        if total > 0 {
            if let Some(w) = self.write_waker.take() {
                w.wake();
            }
        }
        (total, blocked)
    }

    fn free_space(&self) -> usize {
        TX_RING_CAP - self.tx_len
    }

    fn push_tx_byte(&mut self, byte: u8) {
        if self.tx_len >= TX_RING_CAP {
            return;
        }
        let idx = (self.tx_head + self.tx_len) % TX_RING_CAP;
        for (i, slot) in self.tx_buf.iter_mut().enumerate() {
            if i == idx {
                *slot = byte;
            }
        }
        self.tx_len += 1;
    }

    fn push_tx_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push_tx_byte(b);
        }
    }

    fn push_history(&mut self, bytes: &[u8]) {
        let slot_idx = self.hist_head;
        for (idx, slot) in self.history.iter_mut().enumerate() {
            if idx == slot_idx {
                slot.len = bytes.len();
                for (d, &s) in slot.buf.iter_mut().zip(bytes.iter()) {
                    *d = s;
                }
            }
        }
        self.hist_head = (self.hist_head + 1) % HISTORY_CAP;
        if self.hist_count < HISTORY_CAP {
            self.hist_count += 1;
        }
    }

    fn load_history_offset(&mut self, offset_from_newest: usize) {
        let slot_idx = (self.hist_head + HISTORY_CAP - 1 - offset_from_newest) % HISTORY_CAP;
        let [first_h, ..] = &self.history;
        let slot = *self.history.get(slot_idx).unwrap_or(first_h);
        self.edit_len = slot.len;
        for (d, &s) in self.edit_buf.iter_mut().zip(slot.buf.iter()).take(slot.len) {
            *d = s;
        }
        self.redraw_line();
    }

    fn history_up(&mut self) {
        if self.hist_count == 0 {
            return;
        }
        let next = match self.hist_cursor {
            None => 0,
            Some(c) => {
                if c + 1 < self.hist_count {
                    c + 1
                } else {
                    c
                }
            }
        };
        self.hist_cursor = Some(next);
        self.load_history_offset(next);
    }

    fn history_down(&mut self) {
        let Some(cur) = self.hist_cursor else {
            return;
        };
        if cur > 0 {
            let next = cur - 1;
            self.hist_cursor = Some(next);
            self.load_history_offset(next);
        } else {
            self.hist_cursor = None;
            self.edit_len = 0;
            self.redraw_line();
        }
    }

    fn redraw_line(&mut self) {
        self.push_tx_bytes(b"\r\x1b[2K");
        self.push_tx_bytes(PROMPT);
        for i in 0..self.edit_len {
            let b = self.edit_buf.get(i).copied().unwrap_or(0);
            self.push_tx_byte(b);
        }
    }
}

impl OutputSink for VirtualTty {
    fn poll_write(&mut self, data: &[u8], cx: &mut Context<'_>) -> Poll<Result<usize, ShellError>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut consumed = 0usize;
        for &b in data {
            let needed = if b == b'\n' { 2 } else { 1 };
            if self.free_space() < needed {
                break;
            }
            if b == b'\n' {
                self.push_tx_byte(b'\r');
            }
            self.push_tx_byte(b);
            consumed += 1;
        }
        if consumed == 0 {
            self.write_waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(Ok(consumed))
    }
}
