use crate::types::{VfsError, MAX_NAME_LEN, MAX_PATH_LEN};

/// Normalized absolute VFS path (always begins with `/`, no `.`/`..` or trailing `/` except `/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VfsPath {
    buf: [u8; MAX_PATH_LEN],
    len: usize,
}

impl VfsPath {
    pub(crate) const fn root() -> Self {
        let mut buf = [0u8; MAX_PATH_LEN];
        let [first, ..] = &mut buf;
        *first = b'/';
        Self { buf, len: 1 }
    }

    /// Returns the normalized absolute path as `&str`.
    pub fn as_str(&self) -> &str {
        let slice = self.buf.get(..self.len).unwrap_or(&[]);
        core::str::from_utf8(slice).unwrap_or("/")
    }

    /// Returns the parent directory path (returns `"/"` for `"/"`).
    pub fn parent(&self) -> &str {
        let s = self.as_str();
        if s == "/" {
            return "/";
        }
        s.rsplit_once('/')
            .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p })
    }

    /// Returns the final path component, or `None` for root `"/"`.
    pub fn file_name(&self) -> Option<&str> {
        let s = self.as_str();
        if s == "/" {
            return None;
        }
        s.rsplit_once('/').map(|(_, name)| name)
    }

    fn apply_segments(&mut self, raw: &str) -> Result<(), VfsError> {
        for seg in raw.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                self.pop_segment();
                continue;
            }
            self.append_segment(seg)?;
        }
        Ok(())
    }

    fn pop_segment(&mut self) {
        if self.len <= 1 {
            return;
        }
        let mut last_slash = 0usize;
        for (idx, &b) in self.buf.iter().take(self.len).enumerate() {
            if b == b'/' {
                last_slash = idx;
            }
        }
        self.len = if last_slash == 0 { 1 } else { last_slash };
    }

    fn append_segment(&mut self, seg: &str) -> Result<(), VfsError> {
        if seg.len() > MAX_NAME_LEN {
            return Err(VfsError::InvalidInput);
        }
        let need_slash = usize::from(self.len > 1);
        let new_len = self.len + need_slash + seg.len();
        if new_len > MAX_PATH_LEN {
            return Err(VfsError::InvalidInput);
        }
        if need_slash == 1 {
            for (idx, dst) in self.buf.iter_mut().enumerate() {
                if idx == self.len {
                    *dst = b'/';
                }
            }
        }
        let start = self.len + need_slash;
        for (dst, &src) in self.buf.iter_mut().skip(start).zip(seg.as_bytes().iter()) {
            *dst = src;
        }
        self.len = new_len;
        Ok(())
    }
}

/// Normalizes `input` relative to `cwd` into a canonical [`VfsPath`].
pub fn normalize_path(cwd: &str, input: &str) -> Result<VfsPath, VfsError> {
    if input.is_empty() {
        return Err(VfsError::InvalidInput);
    }
    let mut path = VfsPath::root();
    if !input.starts_with('/') {
        if !cwd.starts_with('/') {
            return Err(VfsError::InvalidInput);
        }
        path.apply_segments(cwd)?;
    }
    path.apply_segments(input)?;
    Ok(path)
}
