use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ELF_MAGIC: [u8; 4] = *b"\x7FELF";
pub const ELFCLASS32: u8 = 1;
pub const ELFDATA2LSB: u8 = 1;
pub const EM_ARM: u16 = 40;
pub const PT_LOAD: u32 = 1;
pub const SHF_ALLOC: u32 = 0x2;

pub const RP2040_FLASH_BASE: u32 = 0x1000_0000;
pub const RP2040_FW_LIMIT: u32 = 0x1010_0000;
pub const RP2040_SRAM_BASE: u32 = 0x2000_0000;
pub const RP2040_SRAM_LIMIT: u32 = 0x2004_2000;
pub const DEFAULT_MAX_SRAM_BYTES: usize = 100 * 1024;
pub const DEFAULT_RPI_RP2_VOLUME: &str = "/Volumes/RPI-RP2";

pub const UF2_MAGIC_START0: u32 = 0x0A32_4655;
pub const UF2_MAGIC_START1: u32 = 0x9E5D_5157;
pub const UF2_MAGIC_END: u32 = 0x0AB1_6F30;
pub const UF2_FLAG_FAMILY_ID_PRESENT: u32 = 0x0000_2000;
pub const RP2040_FAMILY_ID: u32 = 0xE48B_FF56;
pub const UF2_BLOCK_SIZE: usize = 512;
pub const UF2_PAYLOAD_SIZE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uf2Options {
    pub release: bool,
    pub deploy: bool,
    pub volume: PathBuf,
    pub max_sram_bytes: usize,
}

impl Default for Uf2Options {
    fn default() -> Self {
        Self {
            release: false,
            deploy: false,
            volume: PathBuf::from(DEFAULT_RPI_RP2_VOLUME),
            max_sram_bytes: DEFAULT_MAX_SRAM_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareLayoutStats {
    pub flash_bytes: usize,
    pub sram_bytes: usize,
    pub block_count: usize,
}

pub fn run_uf2(workspace_root: &Path, opts: &Uf2Options) -> Result<PathBuf, String> {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(workspace_root).args([
        "build",
        "--target",
        "thumbv6m-none-eabi",
        "-p",
        "pico-w-bsp",
    ]);
    if opts.release {
        cmd.arg("--release");
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to run cargo build for pico-w-bsp: {e}"))?;
    if !status.success() {
        return Err(format!("`cargo build` failed with status {status}"));
    }

    let profile = if opts.release { "release" } else { "debug" };
    let target_dir = workspace_root
        .join("target")
        .join("thumbv6m-none-eabi")
        .join(profile);
    let elf_path = target_dir.join("pico-w-bsp");
    let uf2_path = target_dir.join("pico-w-bsp.uf2");

    let elf = fs::read(&elf_path)
        .map_err(|e| format!("failed to read ELF {}: {e}", elf_path.display()))?;
    let (uf2, stats) = elf_to_uf2(&elf, opts.max_sram_bytes)?;
    fs::write(&uf2_path, &uf2)
        .map_err(|e| format!("failed to write UF2 {}: {e}", uf2_path.display()))?;

    println!(
        "UF2 built: {} ({} blocks, flash {} B / 1048576 B, static SRAM {} B / {} B budget)",
        uf2_path.display(),
        stats.block_count,
        stats.flash_bytes,
        stats.sram_bytes,
        opts.max_sram_bytes
    );

    if opts.deploy {
        if !opts.volume.is_dir() {
            return Err(format!(
                "BOOTSEL drive '{}' is not mounted; hold BOOTSEL while plugging in Pico W or pass --volume <path>",
                opts.volume.display()
            ));
        }
        let dest = opts.volume.join("pico-w-bsp.uf2");
        fs::copy(&uf2_path, &dest)
            .map_err(|e| format!("failed to copy UF2 to {}: {e}", dest.display()))?;
        println!("Deployed UF2 to {}", dest.display());
    }

    Ok(uf2_path)
}

pub fn elf_to_uf2(
    elf: &[u8],
    max_sram_bytes: usize,
) -> Result<(Vec<u8>, FirmwareLayoutStats), String> {
    if elf.len() < 52 || elf.get(0..4) != Some(ELF_MAGIC.as_slice()) {
        return Err("invalid ELF header or truncated file".to_owned());
    }
    if elf.get(4).copied() != Some(ELFCLASS32) || elf.get(5).copied() != Some(ELFDATA2LSB) {
        return Err("expected 32-bit little-endian ELF".to_owned());
    }
    let machine = read_u16(elf, 18)?;
    if machine != EM_ARM {
        return Err(format!("expected EM_ARM (40), found {machine}"));
    }

    let phoff = read_u32(elf, 28)? as usize;
    let shoff = read_u32(elf, 32)? as usize;
    let phentsize = read_u16(elf, 42)? as usize;
    let phnum = read_u16(elf, 44)? as usize;
    let shentsize = read_u16(elf, 46)? as usize;
    let shnum = read_u16(elf, 48)? as usize;

    if phentsize < 32 {
        return Err(format!("unexpected ELF phentsize {phentsize}"));
    }

    let mut blocks: BTreeMap<u32, [u8; UF2_PAYLOAD_SIZE]> = BTreeMap::new();
    for i in 0..phnum {
        let base = phoff
            .checked_add(i.saturating_mul(phentsize))
            .ok_or_else(|| "program header offset overflow".to_owned())?;
        let p_type = read_u32(elf, base)?;
        if p_type != PT_LOAD {
            continue;
        }
        let p_offset = read_u32(elf, base + 4)? as usize;
        let p_paddr = read_u32(elf, base + 12)?;
        let p_filesz = read_u32(elf, base + 16)?;
        if p_filesz == 0 {
            continue;
        }
        let end_paddr = p_paddr
            .checked_add(p_filesz)
            .ok_or_else(|| "flash physical address overflow".to_owned())?;
        if p_paddr < RP2040_FLASH_BASE || end_paddr > RP2040_FW_LIMIT {
            return Err(format!(
                "PT_LOAD segment [{p_paddr:#010x}..{end_paddr:#010x}) falls outside 1 MiB firmware partition [0x10000000..0x10100000)"
            ));
        }
        let src_end = p_offset
            .checked_add(p_filesz as usize)
            .ok_or_else(|| "segment file offset overflow".to_owned())?;
        let payload = elf
            .get(p_offset..src_end)
            .ok_or_else(|| "truncated PT_LOAD segment in ELF".to_owned())?;

        for (rel, &byte) in payload.iter().enumerate() {
            let addr = p_paddr + (rel as u32);
            let block_addr = addr & !0xFF;
            let in_block = (addr & 0xFF) as usize;
            let page = blocks.entry(block_addr).or_insert([0u8; UF2_PAYLOAD_SIZE]);
            if let Some(slot) = page.get_mut(in_block) {
                *slot = byte;
            }
        }
    }

    let Some(boot2_block) = blocks.get(&RP2040_FLASH_BASE) else {
        return Err("missing .boot2 stage-2 bootloader block at 0x10000000".to_owned());
    };
    if boot2_block.iter().all(|&b| b == 0) {
        return Err(".boot2 block at 0x10000000 is empty/all-zero".to_owned());
    }

    let mut flash_bytes = 0usize;
    let mut sram_bytes = 0usize;
    if shnum > 0 {
        if shentsize < 40 {
            return Err(format!("unexpected ELF shentsize {shentsize}"));
        }
        for i in 0..shnum {
            let base = shoff
                .checked_add(i.saturating_mul(shentsize))
                .ok_or_else(|| "section header offset overflow".to_owned())?;
            let sh_flags = read_u32(elf, base + 8)?;
            if (sh_flags & SHF_ALLOC) == 0 {
                continue;
            }
            let sh_addr = read_u32(elf, base + 12)?;
            let sh_size = read_u32(elf, base + 20)? as usize;
            if (RP2040_FLASH_BASE..RP2040_FW_LIMIT).contains(&sh_addr) {
                flash_bytes += sh_size;
            } else if (RP2040_SRAM_BASE..RP2040_SRAM_LIMIT).contains(&sh_addr) {
                sram_bytes += sh_size;
            }
        }
    } else {
        flash_bytes = blocks.len() * UF2_PAYLOAD_SIZE;
    }

    if sram_bytes > max_sram_bytes {
        return Err(format!(
            "static SRAM usage {sram_bytes} B exceeds budget {max_sram_bytes} B"
        ));
    }

    let num_blocks = blocks.len();
    let num_blocks_u32 =
        u32::try_from(num_blocks).map_err(|_| "UF2 block count exceeds u32".to_owned())?;
    let mut out = Vec::with_capacity(num_blocks * UF2_BLOCK_SIZE);

    for (block_idx, (target_addr, payload)) in blocks.iter().enumerate() {
        let mut blk = [0u8; UF2_BLOCK_SIZE];
        write_u32(&mut blk, 0, UF2_MAGIC_START0);
        write_u32(&mut blk, 4, UF2_MAGIC_START1);
        write_u32(&mut blk, 8, UF2_FLAG_FAMILY_ID_PRESENT);
        write_u32(&mut blk, 12, *target_addr);
        write_u32(&mut blk, 16, UF2_PAYLOAD_SIZE as u32);
        write_u32(&mut blk, 20, block_idx as u32);
        write_u32(&mut blk, 24, num_blocks_u32);
        write_u32(&mut blk, 28, RP2040_FAMILY_ID);
        if let Some(dst) = blk.get_mut(32..32 + UF2_PAYLOAD_SIZE) {
            dst.copy_from_slice(payload);
        }
        write_u32(&mut blk, UF2_BLOCK_SIZE - 4, UF2_MAGIC_END);
        out.extend_from_slice(&blk);
    }

    Ok((
        out,
        FirmwareLayoutStats {
            flash_bytes,
            sram_bytes,
            block_count: num_blocks,
        },
    ))
}

fn read_u16(buf: &[u8], off: usize) -> Result<u16, String> {
    let bytes = buf
        .get(off..off + 2)
        .ok_or_else(|| "unexpected EOF reading u16 from ELF".to_owned())?;
    let arr: [u8; 2] = bytes
        .try_into()
        .map_err(|_| "slice length mismatch reading u16".to_owned())?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32(buf: &[u8], off: usize) -> Result<u32, String> {
    let bytes = buf
        .get(off..off + 4)
        .ok_or_else(|| "unexpected EOF reading u32 from ELF".to_owned())?;
    let arr: [u8; 4] = bytes
        .try_into()
        .map_err(|_| "slice length mismatch reading u32".to_owned())?;
    Ok(u32::from_le_bytes(arr))
}

fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    if let Some(dst) = buf.get_mut(off..off + 4) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u16(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn build_test_elf(segments: &[(u32, Vec<u8>)], sections: &[(u32, u32, u32)]) -> Vec<u8> {
        let phoff = 52usize;
        let phnum = segments.len();
        let data_start = phoff + phnum * 32;
        let mut raw_data = Vec::new();
        let mut seg_offsets = Vec::new();
        for (_paddr, bytes) in segments {
            seg_offsets.push(data_start + raw_data.len());
            raw_data.extend_from_slice(bytes);
        }
        let shoff = data_start + raw_data.len();
        let shnum = sections.len();

        let total = shoff + shnum * 40;
        let mut elf = vec![0u8; total];
        elf[0..4].copy_from_slice(&ELF_MAGIC);
        elf[4] = ELFCLASS32;
        elf[5] = ELFDATA2LSB;
        put_u16(&mut elf, 18, EM_ARM);
        write_u32(&mut elf, 28, phoff as u32);
        write_u32(&mut elf, 32, shoff as u32);
        put_u16(&mut elf, 42, 32);
        put_u16(&mut elf, 44, phnum as u16);
        put_u16(&mut elf, 46, 40);
        put_u16(&mut elf, 48, shnum as u16);

        for (i, ((paddr, bytes), off)) in segments.iter().zip(seg_offsets.iter()).enumerate() {
            let b = phoff + i * 32;
            write_u32(&mut elf, b, PT_LOAD);
            write_u32(&mut elf, b + 4, *off as u32);
            write_u32(&mut elf, b + 8, *paddr);
            write_u32(&mut elf, b + 12, *paddr);
            write_u32(&mut elf, b + 16, bytes.len() as u32);
            write_u32(&mut elf, b + 20, bytes.len() as u32);
        }
        elf[data_start..data_start + raw_data.len()].copy_from_slice(&raw_data);

        for (i, &(flags, addr, size)) in sections.iter().enumerate() {
            let b = shoff + i * 40;
            write_u32(&mut elf, b + 8, flags);
            write_u32(&mut elf, b + 12, addr);
            write_u32(&mut elf, b + 20, size);
        }
        elf
    }

    #[test]
    fn valid_rp2040_elf_produces_expected_uf2_and_stats() {
        let mut boot2 = vec![0xA5u8; 256];
        boot2[252..256].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        let code_and_data = vec![0x77u8; 300];
        let elf = build_test_elf(
            &[(0x1000_0000, boot2), (0x1000_0100, code_and_data)],
            &[
                (SHF_ALLOC, 0x1000_0000, 256),
                (SHF_ALLOC, 0x1000_0100, 300),
                (SHF_ALLOC, 0x2000_0000, 64),
                (SHF_ALLOC, 0x2000_0040, 128),
            ],
        );

        let (uf2, stats) = elf_to_uf2(&elf, DEFAULT_MAX_SRAM_BYTES).unwrap();
        assert_eq!(stats.block_count, 3);
        assert_eq!(stats.flash_bytes, 556);
        assert_eq!(stats.sram_bytes, 192);
        assert_eq!(uf2.len(), 3 * UF2_BLOCK_SIZE);

        for (idx, chunk) in uf2.as_chunks::<UF2_BLOCK_SIZE>().0.iter().enumerate() {
            assert_eq!(read_u32(chunk, 0).unwrap(), UF2_MAGIC_START0);
            assert_eq!(read_u32(chunk, 4).unwrap(), UF2_MAGIC_START1);
            assert_eq!(read_u32(chunk, 8).unwrap(), UF2_FLAG_FAMILY_ID_PRESENT);
            assert_eq!(
                read_u32(chunk, 12).unwrap(),
                0x1000_0000 + (idx as u32) * 256
            );
            assert_eq!(read_u32(chunk, 16).unwrap(), 256);
            assert_eq!(read_u32(chunk, 20).unwrap(), idx as u32);
            assert_eq!(read_u32(chunk, 24).unwrap(), 3);
            assert_eq!(read_u32(chunk, 28).unwrap(), RP2040_FAMILY_ID);
            assert_eq!(read_u32(chunk, 508).unwrap(), UF2_MAGIC_END);
        }
    }

    #[test]
    fn rejects_etc_partition_overflow_missing_boot2_and_sram_overflow() {
        let overflow_elf = build_test_elf(&[(0x100F_FF80, vec![0xAA; 256])], &[]);
        let err = elf_to_uf2(&overflow_elf, DEFAULT_MAX_SRAM_BYTES).unwrap_err();
        assert!(err.contains("outside 1 MiB firmware partition"), "{err}");

        let no_boot2_elf = build_test_elf(&[(0x1000_0100, vec![0xAA; 64])], &[]);
        let err = elf_to_uf2(&no_boot2_elf, DEFAULT_MAX_SRAM_BYTES).unwrap_err();
        assert!(err.contains("missing .boot2"), "{err}");

        let over_sram_elf = build_test_elf(
            &[(0x1000_0000, vec![0x55; 256])],
            &[(SHF_ALLOC, 0x2000_0000, 120 * 1024)],
        );
        let err = elf_to_uf2(&over_sram_elf, DEFAULT_MAX_SRAM_BYTES).unwrap_err();
        assert!(err.contains("exceeds budget"), "{err}");
    }
}
