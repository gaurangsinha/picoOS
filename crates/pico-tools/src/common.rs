use core::task::{Context, Poll};

use pico_hal_traits::HalBundle;
use pico_shell::{ExecEnv, ShellError, StageIo};
use pico_vfs::VfsError;

pub(crate) fn copy_path_into(dst: &mut [u8], path: &str) -> Result<u8, &'static str> {
    if path.is_empty() || path.len() > dst.len() {
        return Err("path too long\n");
    }
    for (d, &s) in dst.iter_mut().zip(path.as_bytes().iter()) {
        *d = s;
    }
    Ok(path.len() as u8)
}

pub(crate) fn path_str(buf: &[u8], len: u8) -> &str {
    let slice = buf.get(..usize::from(len)).unwrap_or(&[]);
    core::str::from_utf8(slice).unwrap_or("")
}

pub(crate) fn fail_msg<H: HalBundle>(
    io: &StageIo,
    env: &mut ExecEnv<'_, '_, '_, H>,
    cx: &mut Context<'_>,
    msg: &[u8],
) -> Poll<u8> {
    io.write_err(env, msg, cx);
    Poll::Ready(1)
}

pub(crate) fn fail_vfs<H: HalBundle>(
    io: &StageIo,
    env: &mut ExecEnv<'_, '_, '_, H>,
    cx: &mut Context<'_>,
    err: VfsError,
) -> Poll<u8> {
    io.write_err(env, err.as_str().as_bytes(), cx);
    io.write_err(env, b"\n", cx);
    Poll::Ready(1)
}

pub(crate) fn fail_shell<H: HalBundle>(
    io: &StageIo,
    env: &mut ExecEnv<'_, '_, '_, H>,
    cx: &mut Context<'_>,
    err: ShellError,
) -> Poll<u8> {
    io.write_err(env, err.as_str().as_bytes(), cx);
    io.write_err(env, b"\n", cx);
    Poll::Ready(1)
}

pub(crate) fn write_slice_step<H: HalBundle>(
    io: &mut StageIo,
    env: &mut ExecEnv<'_, '_, '_, H>,
    buf: &[u8],
    len: usize,
    pos: &mut u16,
    cx: &mut Context<'_>,
) -> Poll<u8> {
    while usize::from(*pos) < len {
        let slice = buf.get(usize::from(*pos)..len).unwrap_or(&[]);
        match io.poll_write(env, slice, cx) {
            Poll::Ready(Ok(n)) => *pos += n as u16,
            Poll::Ready(Err(e)) => return fail_shell(io, env, cx, e),
            Poll::Pending => return Poll::Pending,
        }
    }
    Poll::Ready(0)
}

pub(crate) fn push_bytes(buf: &mut [u8], len: &mut usize, src: &[u8]) {
    let free = buf.len().saturating_sub(*len);
    let count = src.len().min(free);
    for (d, &s) in buf.iter_mut().skip(*len).zip(src.iter()).take(count) {
        *d = s;
    }
    *len += count;
}

pub(crate) fn push_u64_dec(buf: &mut [u8], len: &mut usize, mut val: u64) {
    if val == 0 {
        push_bytes(buf, len, b"0");
        return;
    }
    let mut rev = [0u8; 20];
    let mut rlen = 0usize;
    while val > 0 {
        let digit = (val % 10) as u8 + b'0';
        for (idx, slot) in rev.iter_mut().enumerate() {
            if idx == rlen {
                *slot = digit;
            }
        }
        rlen += 1;
        val /= 10;
    }
    for i in 0..rlen {
        let target = rlen - 1 - i;
        let mut ch = [b'0'; 1];
        for (j, &r) in rev.iter().enumerate() {
            if j == target {
                ch = [r];
            }
        }
        push_bytes(buf, len, &ch);
    }
}
