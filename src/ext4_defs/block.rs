use super::BLOCK_SIZE;
use crate::prelude::*;

pub(crate) fn block_byte_offset(block: u64) -> u64 {
    block
        .checked_mul(BLOCK_SIZE as u64)
        .expect("disk block byte offset overflow")
}

fn legacy_offset(offset: u64, len: usize) -> usize {
    offset
        .checked_add(len.saturating_sub(1) as u64)
        .and_then(|last| usize::try_from(last).ok())
        .expect("disk range does not fit legacy BlockDevice; implement the u64 methods");
    usize::try_from(offset).expect("disk offset does not fit legacy BlockDevice")
}

pub trait BlockDevice: Send + Sync + Any {
    fn read_offset(&self, offset: usize) -> Vec<u8>;
    fn write_offset(&self, offset: usize, data: &[u8]);

    /// Read one block starting at a filesystem-relative byte offset, which may be unaligned.
    /// The default panics if the range cannot be addressed by the legacy device.
    fn read_offset_u64(&self, offset: u64) -> Vec<u8> {
        self.read_offset(legacy_offset(offset, BLOCK_SIZE))
    }

    /// Write bytes at a filesystem-relative byte offset, which may be unaligned.
    /// The default panics if the range cannot be addressed by the legacy device.
    fn write_offset_u64(&self, offset: u64, data: &[u8]) {
        self.write_offset(legacy_offset(offset, data.len()), data);
    }
}

pub struct Block {
    pub disk_offset: u64,
    pub data: Vec<u8>,
}

impl Block {
    /// Load the block from the disk.
    pub fn load(block_device: &Arc<dyn BlockDevice>, offset: usize) -> Self {
        Self::load_u64(block_device, offset as u64)
    }

    /// Load a block by filesystem-relative byte offset, not a slice index.
    pub fn load_u64(block_device: &Arc<dyn BlockDevice>, offset: u64) -> Self {
        offset
            .checked_add(BLOCK_SIZE as u64 - 1)
            .expect("disk read range overflow");
        let data = block_device.read_offset_u64(offset);
        Block {
            disk_offset: offset,
            data,
        }
    }

    /// Load the block from inode block
    pub fn load_inode_root_block(data: &[u32; 15]) -> Self {
        let data_bytes: &[u8; 60] = unsafe { core::mem::transmute(data) };
        Block {
            disk_offset: 0,
            data: data_bytes.to_vec(),
        }
    }

    /// Read the block as a specific type.
    pub fn read_as<T: Copy>(&self) -> T {
        unsafe {
            let ptr = self.data.as_ptr() as *const T;
            ptr.read_unaligned()
        }
    }

    /// Read the block as a specific type at a specific offset.
    pub fn read_offset_as<T: Copy>(&self, offset: usize) -> T {
        unsafe {
            let ptr = self.data.as_ptr().add(offset) as *const T;
            ptr.read_unaligned()
        }
    }

    /// Read the block as a specific type mutably.
    pub fn read_as_mut<T: Copy>(&mut self) -> &mut T {
        unsafe {
            let ptr = self.data.as_mut_ptr() as *mut T;
            &mut *ptr
        }
    }

    /// Read the block as a specific type mutably at a specific offset.
    pub fn read_offset_as_mut<T: Copy>(&mut self, offset: usize) -> &mut T {
        unsafe {
            let ptr = self.data.as_mut_ptr().add(offset) as *mut T;
            &mut *ptr
        }
    }

    /// Write data to the block starting at a specific offset.
    pub fn write_offset(&mut self, offset: usize, data: &[u8], len: usize) {
        let end = offset + len;
        if end <= self.data.len() {
            let slice_end = len.min(data.len());
            self.data[offset..end].copy_from_slice(&data[..slice_end]);
        } else {
            panic!("Write would overflow the block buffer");
        }
    }
}

impl Block {
    pub fn sync_blk_to_disk(&self, block_device: &Arc<dyn BlockDevice>) {
        block_device.write_offset_u64(self.disk_offset, &self.data);
    }
}
