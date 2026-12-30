use ext4_rs::{
    ext4_crc32c, BlockDevice, CheckedError, CheckedExt4, Ext4, FallibleBlockDevice,
    WritableBlockDevice,
};

use std::sync::Arc;

const B: usize = 4096;
const INO: u32 = 12;
const INODE: usize = 4 * B + 11 * 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Size,
    Read(u64),
    Write(u64),
    Bounds,
}

struct Image {
    bytes: Vec<u8>,
    fault: Option<Fault>,
}

impl FallibleBlockDevice for &mut Image {
    type Error = Fault;

    fn size_bytes(&self) -> Result<u64, Fault> {
        match self.fault {
            Some(Fault::Size) => Err(Fault::Size),
            _ => Ok(self.bytes.len() as u64),
        }
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Fault> {
        if self.fault == Some(Fault::Read(offset)) {
            return Err(Fault::Read(offset));
        }
        let start = usize::try_from(offset).map_err(|_| Fault::Bounds)?;
        let end = start.checked_add(buf.len()).ok_or(Fault::Bounds)?;
        buf.copy_from_slice(self.bytes.get(start..end).ok_or(Fault::Bounds)?);
        Ok(())
    }
}

impl WritableBlockDevice for &mut Image {
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<(), Fault> {
        if self.fault == Some(Fault::Write(offset)) {
            return Err(Fault::Write(offset));
        }
        let start = usize::try_from(offset).map_err(|_| Fault::Bounds)?;
        let end = start.checked_add(data.len()).ok_or(Fault::Bounds)?;
        self.bytes
            .get_mut(start..end)
            .ok_or(Fault::Bounds)?
            .copy_from_slice(data);
        Ok(())
    }
}

fn put16(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn put32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn crc(seed: u32, bytes: &[u8]) -> u32 {
    ext4_crc32c(seed, bytes, bytes.len() as u32)
}

fn seal_super(bytes: &mut [u8]) {
    let sb = &mut bytes[1024..2048];
    let checksum = crc(u32::MAX, &sb[..1020]);
    put32(sb, 1020, checksum);
}

fn inode_seed() -> u32 {
    crc(crc(45, &INO.to_le_bytes()), &[0; 4])
}

fn seal_inode(bytes: &mut [u8]) {
    let raw = &mut bytes[INODE..INODE + 256];
    put16(raw, 124, 0);
    put16(raw, 130, 0);
    let checksum = crc(inode_seed(), raw);
    put16(raw, 124, checksum as u16);
    put16(raw, 130, (checksum >> 16) as u16);
}

fn extent_header(buf: &mut [u8], count: u16, max: u16, depth: u16) {
    put16(buf, 0, 0xf30a);
    put16(buf, 2, count);
    put16(buf, 4, max);
    put16(buf, 6, depth);
}

fn extent(buf: &mut [u8], entry: usize, logical: u32, len: u16, physical: u32) {
    let start = 12 * (entry + 1);
    put32(buf, start, logical);
    put16(buf, start + 4, len);
    put32(buf, start + 8, physical);
}

fn image() -> Image {
    let mut bytes = vec![0u8; B * 16];
    let sb = &mut bytes[1024..2048];
    put32(sb, 0, 16);
    put32(sb, 4, 16);
    put32(sb, 0x18, 2);
    put32(sb, 0x1c, 2);
    put32(sb, 0x20, 16);
    put32(sb, 0x24, 16);
    put32(sb, 0x28, 16);
    put16(sb, 0x38, 0xef53);
    put16(sb, 0x3a, 1);
    put32(sb, 0x4c, 1);
    put32(sb, 0x54, 11);
    put16(sb, 0x58, 256);
    put32(sb, 0x60, 0x20c0);
    put32(sb, 0x64, 0x400);
    put16(sb, 0xfe, 64);
    sb[0x175] = 1;
    put32(sb, 0x270, 45);
    seal_super(&mut bytes);

    bytes[3 * B + 1] = 1 << 3;
    let bitmap_crc = crc(45, &bytes[3 * B..3 * B + 2]);
    let desc = &mut bytes[B..B + 64];
    put32(desc, 0, 2);
    put32(desc, 4, 3);
    put32(desc, 8, 4);
    put16(desc, 26, bitmap_crc as u16);
    put16(desc, 58, (bitmap_crc >> 16) as u16);
    let checksum = crc(crc(45, &[0; 4]), desc);
    put16(desc, 30, checksum as u16);

    let inode = &mut bytes[INODE..INODE + 256];
    put16(inode, 0, 0o100644);
    put32(inode, 4, (4 * B - 1) as u32);
    put16(inode, 26, 1);
    put32(inode, 32, 0x80000);
    put16(inode, 128, 32);
    extent_header(&mut inode[40..100], 1, 4, 1);
    put32(inode, 56, 5);
    seal_inode(&mut bytes);

    let leaf = &mut bytes[5 * B..6 * B];
    extent_header(leaf, 3, 340, 0);
    extent(leaf, 0, 0, 1, 7);
    extent(leaf, 1, 1, 1, 9);
    extent(leaf, 2, 3, 32769, 10);
    let checksum = crc(inode_seed(), &leaf[..4092]);
    put32(leaf, 4092, checksum);
    bytes[7 * B..8 * B].fill(1);
    bytes[9 * B..10 * B].fill(2);
    bytes[10 * B..11 * B].fill(3);
    Image { bytes, fault: None }
}

#[test]
fn reads_extents_holes_unwritten_and_eof() {
    let mut image = image();
    let fs = CheckedExt4::open(&mut image).unwrap();
    let mut buf = [0xff; 3 * B + 1];
    assert_eq!(fs.read_at(INO, B as u64 - 1, &mut buf), Ok(3 * B));
    assert_eq!(buf[0], 1);
    assert!(buf[1..B + 1].iter().all(|&b| b == 2));
    assert!(buf[B + 1..3 * B].iter().all(|&b| b == 0));
    assert_eq!(buf[3 * B], 0xff);
    assert_eq!(fs.read_at(INO, u64::MAX, &mut buf), Ok(0));
    assert_eq!(
        fs.read_at(INO + 1, 0, &mut buf),
        Err(CheckedError::NotFound)
    );
}

#[test]
fn returns_original_errors_from_every_read_stage() {
    let mut image = image();
    for fault in [Fault::Size, Fault::Read(1024)] {
        image.fault = Some(fault);
        assert_eq!(
            CheckedExt4::open(&mut image).err(),
            Some(CheckedError::Io(fault))
        );
    }
    for offset in [B, 3 * B, INODE, 5 * B, 7 * B] {
        let fault = Fault::Read(offset as u64);
        image.fault = Some(fault);
        let fs = CheckedExt4::open(&mut image).unwrap();
        assert_eq!(fs.read_at(INO, 0, &mut [0]), Err(CheckedError::Io(fault)));
    }
}

#[test]
fn rejects_unsupported_dirty_and_invalid_superblocks() {
    for (offset, replacement, expected) in [
        (0x38, 0, CheckedError::InvalidSuperblock),
        (0x20, 0, CheckedError::InvalidSuperblock),
        (4, 17, CheckedError::InvalidSuperblock),
        (0x18, 0, CheckedError::UnsupportedFeatures),
        (0x60, 0x20d0, CheckedError::UnsupportedFeatures),
        (0x3a, 2, CheckedError::RecoveryRequired),
        (0x60, 0x20c4, CheckedError::RecoveryRequired),
        (0x64, 0x10400, CheckedError::RecoveryRequired),
        (0xe8, 2, CheckedError::RecoveryRequired),
    ] {
        let mut image = image();
        put32(&mut image.bytes, 1024 + offset, replacement);
        seal_super(&mut image.bytes);
        assert_eq!(CheckedExt4::open(&mut image).err(), Some(expected));
    }
    let mut image = image();
    image.bytes[1024 + 0x68] ^= 1;
    assert_eq!(
        CheckedExt4::open(&mut image).err(),
        Some(CheckedError::InvalidSuperblock)
    );
}

#[test]
fn rejects_corrupt_accessed_metadata() {
    for offset in [B + 8, 3 * B + 1, INODE + 24, 5 * B + 20] {
        let mut image = image();
        image.bytes[offset] ^= 1;
        let fs = CheckedExt4::open(&mut image).unwrap();
        assert_eq!(
            fs.read_at(INO, 0, &mut [0]),
            Err(CheckedError::InvalidMetadata)
        );
    }
    let mut image = image();
    let leaf = &mut image.bytes[5 * B..6 * B];
    extent(leaf, 1, 0, 1, 16);
    let checksum = crc(inode_seed(), &leaf[..4092]);
    put32(leaf, 4092, checksum);
    let fs = CheckedExt4::open(&mut image).unwrap();
    assert_eq!(
        fs.read_at(INO, 0, &mut [0]),
        Err(CheckedError::InvalidMetadata)
    );
}

#[test]
fn checked_writes_require_opt_in_and_preflight_ranges() {
    let mut image = image();
    let mut fs = CheckedExt4::open(&mut image).unwrap();
    assert_eq!(fs.write_at(INO, 0, &[8]), Err(CheckedError::ReadOnly));
    let mut fs = CheckedExt4::open_writable(fs.into_device()).unwrap();
    for offset in [2 * B - 1, 3 * B, 4 * B - 2] {
        assert_eq!(
            fs.write_at(INO, offset as u64, &[8, 9]),
            Err(CheckedError::UnsupportedWrite)
        );
    }
    assert_eq!(fs.write_at(INO, B as u64 - 1, &[8, 9]), Ok(2));
    let mut buf = [0; 3];
    assert_eq!(fs.read_at(INO, B as u64 - 1, &mut buf), Ok(3));
    assert_eq!(buf, [8, 9, 2]);
    assert_eq!(image.bytes[10 * B], 3);
    assert_eq!(image.bytes[10 * B - 1], 2);
}

#[test]
fn returns_write_errors_without_claiming_rollback_or_success() {
    let mut image = image();
    let fault = Fault::Write(9 * B as u64);
    image.fault = Some(fault);
    let mut fs = CheckedExt4::open_writable(&mut image).unwrap();
    assert_eq!(
        fs.write_at(INO, B as u64 - 1, &[8, 9]),
        Err(CheckedError::Io(fault))
    );
    let mut buf = [0; 2];
    assert_eq!(fs.read_at(INO, B as u64 - 1, &mut buf), Ok(2));
    assert_eq!(buf, [8, 2]);
}

#[test]
fn clean_journaled_volume_is_read_only() {
    let mut image = image();
    put32(&mut image.bytes, 1024 + 0x5c, 4);
    seal_super(&mut image.bytes);
    assert!(CheckedExt4::open(&mut image).is_ok());
    assert_eq!(
        CheckedExt4::open_writable(&mut image).err(),
        Some(CheckedError::UnsupportedWrite)
    );
}

fn path_image() -> Image {
    let mut img = image();
    let desc = &mut img.bytes[B..B + 64];
    let bitmap_crc = crc(45, &[2, 1 << 3]);
    put16(desc, 26, bitmap_crc as u16);
    put16(desc, 58, (bitmap_crc >> 16) as u16);
    put16(desc, 30, 0);
    let checksum = crc(crc(45, &[0; 4]), desc);
    put16(desc, 30, checksum as u16);
    img.bytes[3 * B] = 2;

    let raw = &mut img.bytes[4 * B + 256..4 * B + 512];
    put16(raw, 0, 0o40755);
    put32(raw, 4, B as u32);
    put16(raw, 26, 2);
    put32(raw, 32, 0x80000);
    extent_header(&mut raw[40..100], 1, 4, 0);
    extent(&mut raw[40..100], 0, 0, 1, 6);
    seal_root(&mut img);

    let dir = &mut img.bytes[6 * B..7 * B];
    for (pos, ino, len, name) in [
        (0, 2, 12, &b"."[..]),
        (12, 2, 12, &b".."[..]),
        (24, INO, 12, &b"\xff"[..]),
        (36, 0, 4048, &b""[..]),
    ] {
        put32(dir, pos, ino);
        put16(dir, pos + 4, len);
        put16(dir, pos + 6, name.len() as u16);
        dir[pos + 8..pos + 8 + name.len()].copy_from_slice(name);
    }
    dir[B - 12..B - 4].copy_from_slice(&[0, 0, 0, 0, 12, 0, 0, 0xde]);
    seal_dir(&mut img);
    img
}

fn root_seed() -> u32 {
    crc(crc(45, &2u32.to_le_bytes()), &[0; 4])
}

fn seal_root(img: &mut Image) {
    let raw = &mut img.bytes[4 * B + 256..4 * B + 512];
    put16(raw, 124, 0);
    let sum = crc(root_seed(), raw);
    put16(raw, 124, sum as u16);
}

fn seal_dir(img: &mut Image) {
    let dir = &mut img.bytes[6 * B..7 * B];
    let sum = crc(root_seed(), &dir[..B - 12]);
    put32(dir, B - 4, sum);
}

#[test]
fn lookup_checks_absolute_byte_paths_and_propagates_io() {
    let mut img = path_image();
    let fs = CheckedExt4::open(&mut img).unwrap();
    assert_eq!(fs.lookup_path(b"/\xff"), Ok(INO));
    assert_eq!(fs.lookup_path("/missing"), Err(CheckedError::NotFound));
    for path in [
        "", "/", "relative", "//file", "/file/", "/./file", "/../file", "/nul\0",
    ] {
        assert_eq!(fs.lookup_path(path), Err(CheckedError::InvalidPath));
    }
    assert_eq!(
        fs.lookup_path(format!("/{}", "x".repeat(256))),
        Err(CheckedError::InvalidPath)
    );
    assert_eq!(
        fs.lookup_path("/a".repeat(2049)),
        Err(CheckedError::InvalidPath)
    );

    let fault = Fault::Read(6 * B as u64);
    fs.into_device().fault = Some(fault);
    let fs = CheckedExt4::open(&mut img).unwrap();
    assert_eq!(fs.lookup_path(b"/\xff"), Err(CheckedError::Io(fault)));
}

#[test]
fn lookup_rejects_bad_directory_blocks_and_unsupported_layouts() {
    for (offset, value) in [(24, 17), (28, 10), (30, 5), (40, 4096)] {
        let mut img = path_image();
        put16(&mut img.bytes, 6 * B + offset, value);
        seal_dir(&mut img);
        let fs = CheckedExt4::open(&mut img).unwrap();
        assert_eq!(fs.lookup_path(b"/\xff"), Err(CheckedError::InvalidMetadata));
    }
    let mut img = path_image();
    img.bytes[7 * B - 1] ^= 1;
    let fs = CheckedExt4::open(&mut img).unwrap();
    assert_eq!(fs.lookup_path(b"/\xff"), Err(CheckedError::InvalidMetadata));

    for (offset, value, expected) in [
        (32, 0x81000, CheckedError::UnsupportedDirectory),
        (4, 2 * B as u32, CheckedError::InvalidMetadata),
    ] {
        let mut img = path_image();
        put32(&mut img.bytes, 4 * B + 256 + offset, value);
        seal_root(&mut img);
        let fs = CheckedExt4::open(&mut img).unwrap();
        assert_eq!(fs.lookup_path("/missing"), Err(expected));
    }
}

#[test]
fn lookup_stops_before_reading_directory_block_past_budget() {
    let mut img = path_image();
    let mut empty = [0; B];
    put16(&mut empty, 4, (B - 12) as u16);
    empty[B - 12..B - 4].copy_from_slice(&[0, 0, 0, 0, 12, 0, 0, 0xde]);
    let sum = crc(root_seed(), &empty[..B - 12]);
    put32(&mut empty, B - 4, sum);

    let blocks = 6 + 4097;
    img.bytes.resize(blocks * B, 0);
    for offset in [4, 0x20, 0x24] {
        put32(&mut img.bytes, 1024 + offset, blocks as u32);
    }
    seal_super(&mut img.bytes);
    let raw = &mut img.bytes[4 * B + 256..4 * B + 512];
    put32(raw, 4, (4097 * B) as u32);
    extent(&mut raw[40..100], 0, 0, 4097, 6);
    seal_root(&mut img);
    for block in img.bytes[6 * B..].chunks_exact_mut(B) {
        block.copy_from_slice(&empty);
    }
    img.fault = Some(Fault::Read((6 + 4096) * B as u64));
    let fs = CheckedExt4::open(&mut img).unwrap();
    assert_eq!(fs.lookup_path("/missing"), Err(CheckedError::LookupLimit));
}

#[test]
fn ext4_open_still_uses_the_original_block_device_contract() {
    struct Legacy(Vec<u8>);

    impl BlockDevice for Legacy {
        fn read_offset(&self, offset: usize) -> Vec<u8> {
            self.0[offset..offset + B].to_vec()
        }

        fn write_offset(&self, _: usize, _: &[u8]) {
            panic!("open should not write")
        }
    }

    let fs = Ext4::open(Arc::new(Legacy(image().bytes)));
    assert_eq!(fs.super_block.block_size(), B as u32);
    let mut buf = [0; 2];
    assert_eq!(fs.read_at(INO, B - 1, &mut buf).unwrap(), 2);
    assert_eq!(buf, [1, 2]);
}

#[test]
fn checked_offsets_cross_4_gib_on_disk_and_in_the_file() {
    const WIDE: u64 = 1 << 32;
    const LOGICAL: u32 = (WIDE / B as u64) as u32;

    struct Sparse(Image);

    impl FallibleBlockDevice for Sparse {
        type Error = Fault;

        fn size_bytes(&self) -> Result<u64, Fault> {
            Ok(WIDE + 16 * B as u64)
        }

        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Fault> {
            let physical = if offset >= WIDE {
                offset - WIDE + 7 * B as u64
            } else {
                offset
            };
            let start = usize::try_from(physical).map_err(|_| Fault::Bounds)?;
            let end = start.checked_add(buf.len()).ok_or(Fault::Bounds)?;
            buf.copy_from_slice(self.0.bytes.get(start..end).ok_or(Fault::Bounds)?);
            Ok(())
        }
    }

    let mut image = image();
    let sb = &mut image.bytes[1024..2048];
    put32(sb, 0, 33 * 16);
    put32(sb, 4, LOGICAL + 16);
    put32(sb, 0x20, 32768);
    put32(sb, 0x24, 32768);
    seal_super(&mut image.bytes);

    let raw = &mut image.bytes[INODE..INODE + 256];
    put32(raw, 4, 4);
    put32(raw, 108, 1);
    extent_header(&mut raw[40..100], 2, 4, 0);
    extent(&mut raw[40..100], 0, LOGICAL - 1, 1, 7);
    extent(&mut raw[40..100], 1, LOGICAL, 1, LOGICAL);
    seal_inode(&mut image.bytes);
    image.bytes[8 * B - 1] = 6;
    image.bytes[7 * B] = 7;

    let fs = CheckedExt4::open(Sparse(image)).unwrap();
    let mut buf = [0; 2];
    assert_eq!(fs.read_at(INO, WIDE - 1, &mut buf), Ok(2));
    assert_eq!(buf, [6, 7]);
}
