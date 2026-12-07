use crate::types::VfsError;

/// Stack-allocated UTF-8 text formatting buffer with zero heap allocation.
pub struct TextBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Default for TextBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> TextBuf<N> {
    /// Creates an empty text buffer.
    pub const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    /// Returns the written bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or(&[])
    }

    /// Returns the written contents as UTF-8 `&str`.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }

    /// Appends a single ASCII byte.
    pub fn push_byte(&mut self, byte: u8) -> Result<(), VfsError> {
        slice_push_byte(&mut self.buf, &mut self.len, byte)
    }

    /// Appends a string slice.
    pub fn push_str(&mut self, text: &str) -> Result<(), VfsError> {
        slice_push_str(&mut self.buf, &mut self.len, text)
    }

    /// Appends an unsigned decimal integer.
    pub fn push_u64(&mut self, val: u64) -> Result<(), VfsError> {
        slice_push_u64(&mut self.buf, &mut self.len, val)
    }

    /// Appends a signed decimal integer.
    pub fn push_i32(&mut self, val: i32) -> Result<(), VfsError> {
        slice_push_i32(&mut self.buf, &mut self.len, val)
    }

    /// Appends a dotted IPv4 address.
    pub fn push_ipv4(&mut self, ip: [u8; 4]) -> Result<(), VfsError> {
        slice_push_ipv4(&mut self.buf, &mut self.len, ip)
    }

    /// Appends tenths-of-a-degree Celsius formatted as e.g. `"24.3"` or `"-5.2"`.
    pub fn push_deci_c(&mut self, deci_c: i16) -> Result<(), VfsError> {
        slice_push_deci_c(&mut self.buf, &mut self.len, deci_c)
    }
}

fn slice_push_byte(buf: &mut [u8], len: &mut usize, byte: u8) -> Result<(), VfsError> {
    if *len >= buf.len() {
        return Err(VfsError::NoSpace);
    }
    for (idx, slot) in buf.iter_mut().enumerate() {
        if idx == *len {
            *slot = byte;
        }
    }
    *len += 1;
    Ok(())
}

fn slice_push_str(buf: &mut [u8], len: &mut usize, text: &str) -> Result<(), VfsError> {
    for &b in text.as_bytes() {
        slice_push_byte(buf, len, b)?;
    }
    Ok(())
}

fn slice_push_u64(buf: &mut [u8], len: &mut usize, mut val: u64) -> Result<(), VfsError> {
    if val == 0 {
        return slice_push_byte(buf, len, b'0');
    }
    let mut digits = [0u8; 20];
    let mut count = 0usize;
    for slot in &mut digits {
        *slot = b'0' + (val % 10) as u8;
        count += 1;
        val /= 10;
        if val == 0 {
            break;
        }
    }
    for &d in digits.iter().take(count).rev() {
        slice_push_byte(buf, len, d)?;
    }
    Ok(())
}

fn slice_push_i32(buf: &mut [u8], len: &mut usize, val: i32) -> Result<(), VfsError> {
    if val < 0 {
        slice_push_byte(buf, len, b'-')?;
    }
    slice_push_u64(buf, len, u64::from(val.unsigned_abs()))
}

fn slice_push_ipv4(buf: &mut [u8], len: &mut usize, ip: [u8; 4]) -> Result<(), VfsError> {
    for (idx, &octet) in ip.iter().enumerate() {
        if idx > 0 {
            slice_push_byte(buf, len, b'.')?;
        }
        slice_push_u64(buf, len, u64::from(octet))?;
    }
    Ok(())
}

fn slice_push_deci_c(buf: &mut [u8], len: &mut usize, deci_c: i16) -> Result<(), VfsError> {
    if deci_c < 0 {
        slice_push_byte(buf, len, b'-')?;
    }
    let abs = u64::from(deci_c.unsigned_abs());
    slice_push_u64(buf, len, abs / 10)?;
    slice_push_byte(buf, len, b'.')?;
    slice_push_u64(buf, len, abs % 10)
}

/// Parses a trimmed unsigned 64-bit decimal integer.
pub fn parse_u64(input: &str) -> Result<u64, VfsError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(VfsError::InvalidInput);
    }
    trimmed.parse::<u64>().map_err(|_| VfsError::InvalidInput)
}

/// Parses a trimmed unsigned 32-bit decimal integer.
pub fn parse_u32(input: &str) -> Result<u32, VfsError> {
    let val = parse_u64(input)?;
    u32::try_from(val).map_err(|_| VfsError::InvalidInput)
}

/// Parses a trimmed unsigned 16-bit decimal integer.
pub fn parse_u16(input: &str) -> Result<u16, VfsError> {
    let val = parse_u64(input)?;
    u16::try_from(val).map_err(|_| VfsError::InvalidInput)
}

/// Parses a trimmed unsigned 8-bit decimal integer.
pub fn parse_u8(input: &str) -> Result<u8, VfsError> {
    let val = parse_u64(input)?;
    u8::try_from(val).map_err(|_| VfsError::InvalidInput)
}

/// Parses `"0"` as `false` and `"1"` as `true`.
pub fn parse_bool_01(input: &str) -> Result<bool, VfsError> {
    match input.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(VfsError::InvalidInput),
    }
}

/// Parses a non-zero millisecond duration such as `"500"` or `"500ms"`.
pub fn parse_duration_ms(input: &str) -> Result<u64, VfsError> {
    let trimmed = input.trim();
    let num_part = trimmed.strip_suffix("ms").unwrap_or(trimmed).trim();
    let val = parse_u64(num_part)?;
    if val == 0 {
        return Err(VfsError::InvalidInput);
    }
    Ok(val)
}
