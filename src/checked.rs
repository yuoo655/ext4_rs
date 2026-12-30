//! Checked I/O is kept separate from the legacy raw-structure and infallible I/O path.

use alloc::vec::Vec;
use core::fmt;

use crate::ext4_defs::{BLOCK_SIZE, EXT4_EXTENT_MAGIC};
use crate::{ext4_crc32c, EXT4_CRC32_INIT};

const BLOCK: u64 = BLOCK_SIZE as u64;
const LOGICAL_LIMIT: u64 = 1 << 32;
const HAS_JOURNAL: u32 = 0x4;
const FILETYPE: u32 = 0x2;
const EXTENTS: u32 = 0x40;
const BIT64: u32 = 0x80;
const FLEX_BG: u32 = 0x200;
const CSUM_SEED: u32 = 0x2000;
const GDT_CSUM: u32 = 0x10;
const METADATA_CSUM: u32 = 0x400;
const INODE_EXTENTS: u32 = 0x80000;
const BG_INODE_UNINIT: u16 = 1;
const ROOT_INODE: u32 = 2;
const TYPE_MASK: u16 = 0xf000;
const REGULAR: u16 = 0x8000;
const DIRECTORY: u16 = 0x4000;
// Sync, immutable, append-only, nodump, noatime and huge-file accounting.
const DATA_INODE_FLAGS: u32 = INODE_EXTENTS | 0xf8 | 0x40000;
const MAX_PATH_BYTES: usize = 4096;
const MAX_DIR_BLOCKS_PER_LOOKUP: usize = 4096;

/// Exact I/O at filesystem-relative byte offsets, including unaligned offsets.
pub trait FallibleBlockDevice {
    type Error;

    fn size_bytes(&self) -> Result<u64, Self::Error>;

    /// Success means the entire buffer was filled from storage.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error>;
}

/// An additional capability needed only for checked in-place writes.
pub trait WritableBlockDevice: FallibleBlockDevice {
    /// Success means all bytes were written; an error may leave a partial write.
    /// Durability is the backing device's responsibility.
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> Result<(), Self::Error>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckedError<E> {
    Io(E),
    InvalidSuperblock,
    RecoveryRequired,
    UnsupportedFeatures,
    InvalidMetadata,
    NotFound,
    InvalidPath,
    LookupLimit,
    UnsupportedDirectory,
    UnsupportedInode,
    ReadOnly,
    UnsupportedWrite,
}

use CheckedError::*;

impl<E: fmt::Display> fmt::Display for CheckedError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Io(err) => return write!(f, "block device I/O: {err}"),
            InvalidSuperblock => "invalid ext4 superblock or geometry",
            RecoveryRequired => "ext4 volume needs recovery or an offline filesystem check",
            UnsupportedFeatures => "unsupported ext4 format or features",
            InvalidMetadata => "invalid ext4 metadata",
            NotFound => "inode not found",
            InvalidPath => "expected an absolute path with nonempty literal components",
            LookupLimit => "directory scan limit exceeded",
            UnsupportedDirectory => "unsupported directory flags or layout",
            UnsupportedInode => "unsupported inode type or flags",
            ReadOnly => "checked ext4 handle is read-only",
            UnsupportedWrite => "write not supported for this volume, inode or range",
        })
    }
}

impl<E: core::error::Error + 'static> core::error::Error for CheckedError<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Io(err) => Some(err),
            _ => None,
        }
    }
}

/// Opt-in checked access to existing extent-backed regular files by inode or path.
/// The caller must keep the volume offline and stable for the lifetime of this handle.
pub struct CheckedExt4<D> {
    device: D,
    geometry: Geometry,
    writable: bool,
}

struct Geometry {
    blocks: u64,
    blocks_per_group: u64,
    inodes: u32,
    inodes_per_group: u32,
    inode_size: usize,
    first_inode: u32,
    first_after_gdt: u64,
    desc_size: usize,
    seed: Option<u32>,
    legacy_gdt_seed: Option<u16>,
    gdt_csum: bool,
    filetype: bool,
    flex_bg: bool,
    journaled: bool,
}

struct FileInode {
    size: u64,
    mode: u16,
    flags: u32,
    extent_root: [u8; 60],
    seed: Option<u32>,
}

struct Mapping {
    physical: Option<u64>,
    end: u64,
}

fn u16_at(b: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([b[p], b[p + 1]])
}

fn u32_at(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]])
}

fn join(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}

fn crc(seed: u32, data: &[u8]) -> u32 {
    ext4_crc32c(seed, data, data.len() as u32)
}

fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xa001 & 0u16.wrapping_sub(crc & 1));
        }
    }
    crc
}

impl Geometry {
    fn parse<E>(sb: &[u8; 1024], device_bytes: u64) -> Result<Self, CheckedError<E>> {
        if u16_at(sb, 0x38) != 0xef53 {
            return Err(InvalidSuperblock);
        }
        let compat = u32_at(sb, 0x5c);
        let incompat = u32_at(sb, 0x60);
        let ro_compat = u32_at(sb, 0x64);
        // Recovery flag, orphan file needing cleanup, legacy orphan list, or not clean.
        if incompat & 0x4 != 0
            || ro_compat & 0x10000 != 0
            || u32_at(sb, 0xe8) != 0
            || u16_at(sb, 0x3a) != 1
        {
            return Err(RecoveryRequired);
        }
        // Compat: dir prealloc/imagic, journal, xattrs, resize inode, dir index,
        // sparse_super2, stable inodes and a clean orphan file.
        const COMPAT: u32 = 0x3f | 0x200 | 0x800 | 0x1000;
        // Incompat: dirent file type, extents, 64-bit, flex_bg, checksum seed.
        const INCOMPAT: u32 = FILETYPE | EXTENTS | BIT64 | FLEX_BG | CSUM_SEED;
        // RO compat: sparse super, large/huge file, gdt_csum, dir_nlink,
        // extra_isize and metadata_csum.
        const RO_COMPAT: u32 = 0x46b | GDT_CSUM;
        if compat & !COMPAT != 0
            || incompat & !INCOMPAT != 0
            || ro_compat & !RO_COMPAT != 0
            || incompat & EXTENTS == 0
            || u32_at(sb, 0x48) != 0
            || u32_at(sb, 0x4c) != 1
            || u32_at(sb, 0x18) != 2
            || u32_at(sb, 0x1c) != 2
        {
            return Err(UnsupportedFeatures);
        }
        let seed = if ro_compat & METADATA_CSUM != 0 {
            if sb[0x175] != 1 || crc(EXT4_CRC32_INIT, &sb[..1020]) != u32_at(sb, 1020) {
                return Err(InvalidSuperblock);
            }
            Some(if incompat & CSUM_SEED != 0 {
                u32_at(sb, 0x270)
            } else {
                crc(EXT4_CRC32_INIT, &sb[0x68..0x78])
            })
        } else {
            if incompat & CSUM_SEED != 0 {
                return Err(InvalidSuperblock);
            }
            None
        };

        let wide = incompat & BIT64 != 0;
        let hi = u32_at(sb, 0x150);
        let blocks = join(u32_at(sb, 4), if wide { hi } else { 0 });
        let inodes = u32_at(sb, 0);
        let blocks_per_group = u64::from(u32_at(sb, 0x20));
        let inodes_per_group = u32_at(sb, 0x28);
        let inode_size = usize::from(u16_at(sb, 0x58));
        let first_inode = u32_at(sb, 0x54);
        let desc_size = if wide { 64 } else { 32 };
        if u32_at(sb, 0x14) != 0
            || !wide && hi != 0
            || wide && u16_at(sb, 0xfe) != 64
            || blocks <= 1
            || blocks > device_bytes / BLOCK
            || blocks > (1 << 48)
            || !(1..=BLOCK * 8).contains(&blocks_per_group)
            || u64::from(u32_at(sb, 0x24)) != blocks_per_group
            || !(128..=BLOCK as usize).contains(&inode_size)
            || !inode_size.is_power_of_two()
            || inodes_per_group == 0
            || inodes_per_group % 8 != 0
            || u64::from(inodes_per_group) > BLOCK * 8
            || (u64::from(inodes_per_group) * inode_size as u64).div_ceil(BLOCK) > blocks_per_group
            || !(11..=inodes).contains(&first_inode)
        {
            return Err(InvalidSuperblock);
        }
        let groups = blocks.div_ceil(blocks_per_group);
        let first_after_gdt = 1 + (groups * desc_size as u64).div_ceil(BLOCK);
        if u64::from(inodes) != groups * u64::from(inodes_per_group) || first_after_gdt >= blocks {
            return Err(InvalidSuperblock);
        }
        Ok(Self {
            blocks,
            blocks_per_group,
            inodes,
            inodes_per_group,
            inode_size,
            first_inode,
            first_after_gdt,
            desc_size,
            seed,
            legacy_gdt_seed: (seed.is_none() && ro_compat & GDT_CSUM != 0)
                .then(|| crc16(u16::MAX, &sb[0x68..0x78])),
            gdt_csum: ro_compat & GDT_CSUM != 0,
            filetype: incompat & FILETYPE != 0,
            flex_bg: incompat & FLEX_BG != 0,
            journaled: compat & HAS_JOURNAL != 0,
        })
    }
}

impl<D: FallibleBlockDevice> CheckedExt4<D> {
    /// Open a clean volume read-only. Metadata beyond the superblock is checked on access.
    pub fn open(device: D) -> Result<Self, CheckedError<D::Error>> {
        let bytes = device.size_bytes().map_err(Io)?;
        let mut sb = [0; 1024];
        if bytes < 2048 {
            return Err(InvalidSuperblock);
        }
        device.read_exact_at(1024, &mut sb).map_err(Io)?;
        let geometry = Geometry::parse(&sb, bytes)?;
        Ok(Self {
            device,
            geometry,
            writable: false,
        })
    }

    pub fn into_device(self) -> D {
        self.device
    }

    fn read_disk(&self, offset: u64, buf: &mut [u8]) -> Result<(), CheckedError<D::Error>> {
        if offset > self.geometry.blocks * BLOCK
            || buf.len() as u64 > self.geometry.blocks * BLOCK - offset
        {
            return Err(InvalidMetadata);
        }
        self.device.read_exact_at(offset, buf).map_err(Io)
    }

    fn load_inode(&self, ino: u32, allow_root: bool) -> Result<FileInode, CheckedError<D::Error>> {
        let g = &self.geometry;
        if ino > g.inodes || ino < g.first_inode && !(allow_root && ino == ROOT_INODE) {
            return Err(NotFound);
        }
        let group = (ino - 1) / g.inodes_per_group;
        let index = ((ino - 1) % g.inodes_per_group) as usize;
        let mut desc = [0; 64];
        let desc = &mut desc[..g.desc_size];
        self.read_disk(BLOCK + u64::from(group) * g.desc_size as u64, desc)?;
        if let Some(seed) = g.seed {
            let expected = u16_at(desc, 30);
            desc[30..32].fill(0);
            if crc(crc(seed, &group.to_le_bytes()), desc) as u16 != expected {
                return Err(InvalidMetadata);
            }
        } else if let Some(seed) = g.legacy_gdt_seed {
            // CRC16 skips bg_checksum itself, but includes the upper half of a 64-byte descriptor.
            let actual = crc16(
                crc16(crc16(seed, &group.to_le_bytes()), &desc[..30]),
                &desc[32..],
            );
            if actual != u16_at(desc, 30) {
                return Err(InvalidMetadata);
            }
        }
        // EXT4_BG_INODE_UNINIT means the group has no allocated inodes.
        // EXT4_BG_INODE_ZEROED only describes whether the entire table was zeroed.
        if (g.seed.is_some() || g.legacy_gdt_seed.is_some())
            && u16_at(desc, 18) & BG_INODE_UNINIT != 0
        {
            return Err(NotFound);
        }
        let hi = |p| {
            if g.desc_size == 64 {
                u32_at(desc, p)
            } else {
                0
            }
        };
        let bitmap = join(u32_at(desc, 4), hi(36));
        let table = join(u32_at(desc, 8), hi(40));
        let table_blocks = (u64::from(g.inodes_per_group) * g.inode_size as u64).div_ceil(BLOCK);
        if !(g.first_after_gdt..g.blocks).contains(&bitmap)
            || !(g.first_after_gdt..g.blocks).contains(&table)
            || table_blocks > g.blocks - table
            || (table..table + table_blocks).contains(&bitmap)
        {
            return Err(InvalidMetadata);
        }
        if g.legacy_gdt_seed.is_some() {
            let block_bitmap = join(u32_at(desc, 0), hi(32));
            let group_start = u64::from(group) * g.blocks_per_group;
            let group_end = (group_start + g.blocks_per_group).min(g.blocks);
            if !(g.first_after_gdt..g.blocks).contains(&block_bitmap)
                || block_bitmap == bitmap
                || (table..table + table_blocks).contains(&block_bitmap)
                || !g.flex_bg
                    && (!(group_start..group_end).contains(&bitmap)
                        || !(group_start..group_end).contains(&block_bitmap)
                        || table < group_start
                        || table + table_blocks > group_end)
            {
                return Err(InvalidMetadata);
            }
            // bg_itable_unused covers the unused suffix, even in a partially initialized group.
            let unused = u32::from(u16_at(desc, 28))
                | if g.desc_size == 64 {
                    u32::from(u16_at(desc, 50)) << 16
                } else {
                    0
                };
            if unused > g.inodes_per_group {
                return Err(InvalidMetadata);
            }
            if index >= (g.inodes_per_group - unused) as usize {
                return Err(NotFound);
            }
        }

        let mut bitmap_buf = [0; BLOCK as usize];
        let bitmap_buf = &mut bitmap_buf[..g.inodes_per_group as usize / 8];
        self.read_disk(bitmap * BLOCK, bitmap_buf)?;
        if let Some(seed) = g.seed {
            let actual = crc(seed, bitmap_buf);
            if actual as u16 != u16_at(desc, 26)
                || g.desc_size == 64 && (actual >> 16) as u16 != u16_at(desc, 58)
            {
                return Err(InvalidMetadata);
            }
        }
        if bitmap_buf[index / 8] & (1 << (index % 8)) == 0 {
            return Err(NotFound);
        }

        let mut raw = [0; BLOCK as usize];
        let raw = &mut raw[..g.inode_size];
        self.read_disk(table * BLOCK + (index * g.inode_size) as u64, raw)?;
        let extra = if raw.len() > 128 {
            u16_at(raw, 128) as usize
        } else {
            0
        };
        if extra % 4 != 0 || 128 + extra > raw.len() {
            return Err(InvalidMetadata);
        }
        let seed = g
            .seed
            .map(|seed| crc(crc(seed, &ino.to_le_bytes()), &raw[100..104]));
        if let Some(seed) = seed {
            let checksum_lo = u16_at(raw, 124);
            raw[124..126].fill(0);
            let checksum_hi = if extra >= 4 {
                let hi = u16_at(raw, 130);
                raw[130..132].fill(0);
                Some(hi)
            } else {
                None
            };
            let actual = crc(seed, raw);
            if actual as u16 != checksum_lo
                || checksum_hi.is_some_and(|hi| hi != (actual >> 16) as u16)
            {
                return Err(InvalidMetadata);
            }
        }
        if u16_at(raw, 26) == 0 || u32_at(raw, 20) != 0 {
            return Err(InvalidMetadata);
        }
        let mode = u16_at(raw, 0);
        let flags = u32_at(raw, 32);
        let size = if mode & TYPE_MASK == REGULAR {
            join(u32_at(raw, 4), u32_at(raw, 108))
        } else {
            // Without largedir, i_size_high does not extend a directory's size.
            u64::from(u32_at(raw, 4))
        };
        let mut extent_root = [0; 60];
        extent_root.copy_from_slice(&raw[40..100]);
        Ok(FileInode {
            size,
            mode,
            flags,
            extent_root,
            seed,
        })
    }

    fn check_file(inode: &FileInode) -> Result<(), CheckedError<D::Error>> {
        if inode.mode & TYPE_MASK != REGULAR
            || inode.flags & INODE_EXTENTS == 0
            || inode.flags & !DATA_INODE_FLAGS != 0
        {
            return Err(UnsupportedInode);
        }
        if inode.size > LOGICAL_LIMIT * BLOCK {
            return Err(InvalidMetadata);
        }
        Ok(())
    }

    fn file_inode(&self, ino: u32) -> Result<FileInode, CheckedError<D::Error>> {
        let inode = self.load_inode(ino, false)?;
        Self::check_file(&inode)?;
        Ok(inode)
    }

    fn mapping(&self, inode: &FileInode, logical: u64) -> Result<Mapping, CheckedError<D::Error>> {
        let mut node = [0; BLOCK as usize];
        let mut bytes = inode.extent_root.as_slice();
        let mut depth = u16_at(bytes, 6);
        let mut lower = 0;
        let mut upper = LOGICAL_LIMIT;
        let mut root = true;
        let data_range = self.geometry.first_after_gdt..self.geometry.blocks;
        if depth > 5 {
            return Err(InvalidMetadata);
        }
        loop {
            let count = usize::from(u16_at(bytes, 2));
            let capacity = usize::from(u16_at(bytes, 4));
            if u16_at(bytes, 0) != EXT4_EXTENT_MAGIC
                || u16_at(bytes, 6) != depth
                || capacity == 0
                || capacity > (bytes.len() - 12) / 12
                || count > capacity
                || !root && count == 0
                || depth != 0 && count == 0
            {
                return Err(InvalidMetadata);
            }
            if !root {
                if let Some(seed) = inode.seed {
                    let tail = 12 + capacity * 12;
                    if tail + 4 > bytes.len() || crc(seed, &bytes[..tail]) != u32_at(bytes, tail) {
                        return Err(InvalidMetadata);
                    }
                }
            }

            let mut found = Mapping {
                physical: None,
                end: upper,
            };
            let mut child = None;
            let mut previous = lower;
            for (i, entry) in bytes[12..12 + count * 12].chunks_exact(12).enumerate() {
                let start = u64::from(u32_at(entry, 0));
                if start < previous || start >= upper || !root && i == 0 && start != lower {
                    return Err(InvalidMetadata);
                }
                if start > logical {
                    found.end = found.end.min(start);
                }
                if depth == 0 {
                    let raw_len = u64::from(u16_at(entry, 4));
                    let unwritten = raw_len > 32768;
                    let len = if unwritten { raw_len - 32768 } else { raw_len };
                    let physical = join(u32_at(entry, 8), u32::from(u16_at(entry, 6)));
                    let end = start + len;
                    if len == 0
                        || end > upper
                        || !data_range.contains(&physical)
                        || len > self.geometry.blocks - physical
                    {
                        return Err(InvalidMetadata);
                    }
                    previous = end;
                    if (start..end).contains(&logical) {
                        found = Mapping {
                            physical: (!unwritten).then_some(physical + logical - start),
                            end,
                        };
                    }
                } else {
                    let block = join(u32_at(entry, 4), u32::from(u16_at(entry, 8)));
                    if !data_range.contains(&block) {
                        return Err(InvalidMetadata);
                    }
                    previous = start + 1;
                    if start <= logical {
                        child = Some((start, block));
                    }
                }
            }
            match child {
                None => return Ok(found),
                Some((start, block)) => {
                    upper = found.end;
                    lower = start;
                    self.read_disk(block * BLOCK, &mut node)?;
                    bytes = &node;
                    depth -= 1;
                    root = false;
                }
            }
        }
    }

    fn find_child(
        &self,
        dir: &FileInode,
        name: &[u8],
        budget: &mut usize,
    ) -> Result<(u32, u8), CheckedError<D::Error>> {
        if dir.mode & TYPE_MASK != DIRECTORY {
            return Err(UnsupportedInode);
        }
        // Indexed, inline, encrypted and other non-linear directory layouts are unsupported.
        if dir.flags & INODE_EXTENTS == 0 || dir.flags & !DATA_INODE_FLAGS != 0 {
            return Err(UnsupportedDirectory);
        }
        if dir.size == 0 || dir.size % BLOCK != 0 || dir.size > LOGICAL_LIMIT * BLOCK {
            return Err(InvalidMetadata);
        }
        let mut bytes = [0; BLOCK as usize];
        let mut logical = 0;
        let mut map = Mapping {
            physical: None,
            end: 0,
        };
        let mut map_start = 0;
        while logical < dir.size / BLOCK {
            *budget = budget.checked_sub(1).ok_or(LookupLimit)?;
            if logical == map.end {
                map = self.mapping(dir, logical)?;
                map_start = logical;
            }
            let block = map.physical.ok_or(InvalidMetadata)? + logical - map_start;
            self.read_disk(block * BLOCK, &mut bytes)?;
            let mut end = bytes.len();
            if let Some(seed) = dir.seed {
                end -= 12;
                if bytes[end..end + 8] != [0, 0, 0, 0, 12, 0, 0, 0xde]
                    || crc(seed, &bytes[..end]) != u32_at(&bytes, end + 8)
                {
                    return Err(InvalidMetadata);
                }
            }
            let mut pos = 0;
            let mut found = None;
            while pos < end {
                let entry =
                    crate::ext4_defs::DirRecord::decode(&bytes[pos..end], self.geometry.filetype)
                        .ok_or(InvalidMetadata)?;
                let (ino, kind) = (entry.inode, entry.kind);
                if ino > self.geometry.inodes {
                    return Err(InvalidMetadata);
                }
                if ino != 0 {
                    let entry_name = entry.name;
                    if kind > 7
                        || entry_name.is_empty()
                        || entry_name.iter().any(|&b| b == 0 || b == b'/')
                    {
                        return Err(InvalidMetadata);
                    }
                    if entry_name == name {
                        if ino < self.geometry.first_inode || found.is_some() {
                            return Err(InvalidMetadata);
                        }
                        found = Some((ino, kind));
                    }
                }
                pos += entry.len;
            }
            if let Some(child) = found {
                return Ok(child);
            }
            logical += 1;
        }
        Err(NotFound)
    }

    /// Resolve an absolute path to an allocated, extent-backed regular-file inode.
    /// Accepts strings or raw filename bytes. Paths may contain at most 4096 bytes,
    /// and must not contain NUL, empty, `.` or `..` components. Symlinks are not followed.
    /// Only linear extent-backed directories are supported. At most 4096 directory
    /// blocks are scanned across the whole lookup, otherwise `LookupLimit` is returned.
    pub fn lookup_path(&self, path: impl AsRef<[u8]>) -> Result<u32, CheckedError<D::Error>> {
        let path = path.as_ref();
        if path.len() > MAX_PATH_BYTES {
            return Err(InvalidPath);
        }
        let path = path.strip_prefix(b"/").ok_or(InvalidPath)?;
        let components = path.split(|&b| b == b'/');
        if components.clone().any(|part| {
            part.is_empty()
                || part.len() > 255
                || part == b"."
                || part == b".."
                || part.contains(&0)
        }) {
            return Err(InvalidPath);
        }

        let mut budget = MAX_DIR_BLOCKS_PER_LOOKUP;
        let mut inode = self.load_inode(ROOT_INODE, true)?;
        let mut components = components.peekable();
        while let Some(name) = components.next() {
            let (ino, kind) = self.find_child(&inode, name, &mut budget)?;
            inode = self.load_inode(ino, false)?;
            let last = components.peek().is_none();
            if last {
                Self::check_file(&inode)?;
            } else if inode.mode & TYPE_MASK != DIRECTORY {
                return Err(UnsupportedInode);
            }
            // The inode is authoritative; a nonzero type hint must agree with it.
            if kind != 0 && kind != if last { 1 } else { 2 } {
                return Err(InvalidMetadata);
            }
            if last {
                return Ok(ino);
            }
        }
        Err(InvalidPath)
    }

    /// Read up to `buf.len()` bytes from an allocated regular-file inode, clipped at EOF.
    /// Holes and unwritten extents read as zeros. On failure the buffer may be partially filled.
    pub fn read_at(
        &self,
        ino: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, CheckedError<D::Error>> {
        let inode = self.file_inode(ino)?;
        let count = buf.len().min(
            inode
                .size
                .saturating_sub(offset)
                .try_into()
                .unwrap_or(usize::MAX),
        );
        let mut done = 0;
        while done < count {
            let pos = offset + done as u64;
            let map = self.mapping(&inode, pos / BLOCK)?;
            let len = ((count - done) as u64).min(map.end * BLOCK - pos) as usize;
            let dest = &mut buf[done..done + len];
            match map.physical {
                Some(block) => self.read_disk(block * BLOCK + pos % BLOCK, dest)?,
                None => dest.fill(0),
            }
            done += len;
        }
        Ok(done)
    }
}

impl<D: WritableBlockDevice> CheckedExt4<D> {
    /// Enable non-journaled in-place writes on a clean, metadata-checksummed volume.
    /// Only use with a consistent filesystem and exclusive access to its backing storage.
    pub fn open_writable(device: D) -> Result<Self, CheckedError<D::Error>> {
        let mut fs = Self::open(device)?;
        if fs.geometry.journaled || fs.geometry.seed.is_none() || fs.geometry.gdt_csum {
            return Err(UnsupportedWrite);
        }
        fs.writable = true;
        Ok(fs)
    }

    /// Overwrite initialized extent data within EOF. No allocation, timestamps, or
    /// other metadata are changed. An I/O error can leave some bytes written; no rollback.
    pub fn write_at(
        &mut self,
        ino: u32,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, CheckedError<D::Error>> {
        if !self.writable {
            return Err(ReadOnly);
        }
        let inode = self.file_inode(ino)?;
        if inode.flags & 0x30 != 0
            || inode.mode & 0o6000 != 0
            || offset > inode.size
            || data.len() as u64 > inode.size - offset
        {
            return Err(UnsupportedWrite);
        }
        // Preflight the whole mapping before writing so an unsupported range never modifies data.
        let mut plan = Vec::new();
        let mut done = 0;
        while done < data.len() {
            let pos = offset + done as u64;
            let map = self.mapping(&inode, pos / BLOCK)?;
            let block = map.physical.ok_or(UnsupportedWrite)?;
            let len = ((data.len() - done) as u64).min(map.end * BLOCK - pos) as usize;
            plan.push((block * BLOCK + pos % BLOCK, &data[done..done + len]));
            done += len;
        }
        for (pos, bytes) in plan {
            self.device.write_all_at(pos, bytes).map_err(Io)?;
        }
        Ok(done)
    }
}
