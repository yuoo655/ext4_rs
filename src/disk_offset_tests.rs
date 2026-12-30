use crate::ext4_defs::*;
use crate::prelude::*;
use alloc::collections::BTreeMap;

extern crate std;
use std::sync::Mutex;

const BOUNDARY: u64 = 1 << 32;
const INODE: u32 = 2;

#[derive(Default)]
struct SparseDisk(Mutex<BTreeMap<u64, u8>>);

impl BlockDevice for SparseDisk {
    fn read_offset(&self, _: usize) -> Vec<u8> {
        panic!("legacy read dispatched on wide device");
    }

    fn write_offset(&self, _: usize, _: &[u8]) {
        panic!("legacy write dispatched on wide device");
    }

    fn read_offset_u64(&self, offset: u64) -> Vec<u8> {
        let bytes = self.0.lock().unwrap();
        (offset..offset + BLOCK_SIZE as u64)
            .map(|i| bytes.get(&i).copied().unwrap_or(0))
            .collect()
    }

    fn write_offset_u64(&self, offset: u64, data: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .extend((offset..).zip(data.iter().copied()));
    }
}

#[derive(Default)]
struct LegacyDisk(SparseDisk);

impl BlockDevice for LegacyDisk {
    fn read_offset(&self, offset: usize) -> Vec<u8> {
        self.0.read_offset_u64(offset as u64)
    }

    fn write_offset(&self, offset: usize, data: &[u8]) {
        self.0.write_offset_u64(offset as u64, data);
    }
}

fn superblock() -> Ext4Superblock {
    // The on-disk structure contains only integers and arrays of integers.
    let mut sb: Ext4Superblock = unsafe { core::mem::zeroed() };
    sb.inodes_per_group = 16;
    sb.inode_size = 256;
    sb.desc_size = 64;
    sb
}

fn fixture(device: Arc<dyn BlockDevice>, start: u64, data_block: u64, table: u64, leaf: u64) -> Ext4 {
    let sb = superblock();
    let bg = Ext4BlockGroup {
        inode_table_first_block_lo: table as u32,
        inode_table_first_block_hi: (table >> 32) as u32,
        ..Default::default()
    };
    bg.sync_block_group_to_disk(&device, 0, &sb);
    let fs = Ext4 {
        block_device: device,
        super_block: sb,
        system_zone_cache: None,
    };

    let logical = (start / BLOCK_SIZE as u64) as u32;
    let mut inode = Ext4Inode::default();
    inode.mode = InodeFileType::S_IFREG.bits();
    inode.set_size(start + 3 * BLOCK_SIZE as u64);
    let magic_and_count = u32::from(EXT4_EXTENT_MAGIC) | (1 << 16);
    inode.block[..6].copy_from_slice(&[
        magic_and_count,
        4 | (1 << 16),
        0,
        logical,
        leaf as u32,
        (leaf >> 32) as u32,
    ]);
    let inode_pos = table * BLOCK_SIZE as u64 + 256;
    inode.sync_inode_to_disk_u64(&fs.block_device, inode_pos);

    let leaf_words = [
        magic_and_count,
        MAX_EXTENT_INDEX_COUNT as u32,
        0,
        logical,
        3 | ((data_block >> 32) as u32) << 16,
        data_block as u32,
    ];
    let leaf_bytes: Vec<u8> = leaf_words.into_iter().flat_map(u32::to_le_bytes).collect();
    fs.block_device
        .write_offset_u64(leaf * BLOCK_SIZE as u64, &leaf_bytes);
    for i in 0..3 {
        fs.block_device.write_offset_u64(
            (data_block + i) * BLOCK_SIZE as u64,
            &[10 + i as u8; BLOCK_SIZE],
        );
    }

    assert_eq!(fs.inode_disk_pos_u64(INODE), inode_pos);
    fs
}

#[test]
fn wide_file_io_crosses_4_gib_in_both_address_spaces() {
    let disk = Arc::new(SparseDisk::default());
    let start = BOUNDARY - BLOCK_SIZE as u64;
    let fs = fixture(
        disk.clone(),
        start,
        start / BLOCK_SIZE as u64,
        (1 << 32) + 2,
        (1 << 32) + 3,
    );

    assert_eq!(
        fs.ext4_file_read(INODE.into(), 3, BOUNDARY as i64 - 1).unwrap(),
        [10, 11, 11]
    );
    let above = (BOUNDARY + BLOCK_SIZE as u64) as i64;
    assert_eq!(fs.fuse_read(INODE.into(), 0, above, 1, 0, None).unwrap(), [12]);
    assert_eq!(
        fs.ext4_file_write(INODE.into(), BOUNDARY as i64 - 1, &[20, 21]).unwrap(),
        2
    );
    assert_eq!(disk.read_offset_u64(start)[BLOCK_SIZE - 1], 20);
    assert_eq!(disk.read_offset_u64(BOUNDARY)[..2], [21, 11]);
    assert_eq!(fs.fuse_write(INODE.into(), 0, above, &[22], 0, 0, None).unwrap(), 1);
    assert_eq!(disk.read_offset_u64(BOUNDARY + BLOCK_SIZE as u64)[0], 22);

    let mut inode = fs.get_inode_ref(INODE);
    inode.inode.generation = 7;
    fs.write_back_inode(&mut inode);
    assert_eq!(fs.get_inode_ref(INODE).inode.generation, 7);
    assert_eq!(
        fs.ext4_file_read(INODE.into(), 1, -1).unwrap_err().error(),
        Errno::EINVAL
    );
    assert_eq!(
        fs.write_at_u64(INODE, u64::MAX, &[1]).unwrap_err().error(),
        Errno::EFBIG
    );
}

#[test]
fn legacy_device_and_file_callers_still_work() {
    let fs = fixture(Arc::new(LegacyDisk::default()), 0, 8, 2, 3);
    let offset = BLOCK_SIZE - 1;
    let mut buf = [0; 3];
    assert_eq!(fs.read_at(INODE, offset, &mut buf).unwrap(), 3);
    assert_eq!(buf, [10, 11, 11]);
    assert_eq!(fs.write_at(INODE, offset, &[30, 31]).unwrap(), 2);
    assert_eq!(fs.read_at(INODE, offset, &mut buf).unwrap(), 3);
    assert_eq!(buf, [30, 31, 11]);
}

#[test]
fn descriptor_write_keeps_unaligned_offset_above_4_gib() {
    let mut sb = superblock();
    sb.first_data_block = (BOUNDARY / BLOCK_SIZE as u64) as u32 - 1;
    let disk = Arc::new(SparseDisk::default());
    let dev: Arc<dyn BlockDevice> = disk.clone();
    let bg = Ext4BlockGroup {
        block_bitmap_lo: 42,
        ..Default::default()
    };
    bg.sync_block_group_to_disk(&dev, 1, &sb);
    let raw = disk.read_offset_u64(BOUNDARY);
    assert_eq!(&raw[64..68], &42u32.to_le_bytes());
    assert_eq!(
        Ext4BlockGroup::load_new(&dev, &sb, 1).get_block_bitmap_block(&sb),
        42
    );
}

#[test]
#[should_panic(expected = "disk block byte offset overflow")]
fn overflowing_inode_table_address_is_not_dispatched() {
    let sb = superblock();
    let device: Arc<dyn BlockDevice> = Arc::new(SparseDisk::default());
    Ext4BlockGroup {
        inode_table_first_block_hi: u32::MAX,
        ..Default::default()
    }
    .sync_block_group_to_disk(&device, 0, &sb);
    let fs = Ext4 {
        block_device: device,
        super_block: sb,
        system_zone_cache: None,
    };
    fs.inode_disk_pos_u64(INODE);
}

#[test]
#[cfg(target_pointer_width = "32")]
#[should_panic(expected = "disk range does not fit legacy BlockDevice")]
fn legacy_device_rejects_write_crossing_4_gib() {
    LegacyDisk::default().write_offset_u64(BOUNDARY - 1, &[1, 2]);
}

#[test]
#[cfg(target_pointer_width = "32")]
#[should_panic(expected = "disk range does not fit legacy BlockDevice")]
fn legacy_device_rejects_read_at_4_gib() {
    LegacyDisk::default().read_offset_u64(BOUNDARY);
}
