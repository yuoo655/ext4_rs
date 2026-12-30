use crate::ext4_defs::*;
use crate::prelude::*;
use crate::return_errno_with_message;
use crate::utils::path_check;
// use std::time::{Duration, Instant};

pub(super) fn logical_block(block: u64) -> Result<Ext4Lblk> {
    match Ext4Lblk::try_from(block) {
        Ok(block) => Ok(block),
        Err(_) => return_errno_with_message!(Errno::EFBIG, "Logical block number overflow"),
    }
}

impl Ext4 {
    /// Link a child inode to a parent directory
    ///
    /// Params:
    /// parent: &mut Ext4InodeRef - parent directory inode reference
    /// child: &mut Ext4InodeRef - child inode reference
    /// name: &str - name of the child inode
    ///
    /// Returns:
    /// `Result<usize>` - status of the operation
    pub fn link(
        &self,
        parent: &mut Ext4InodeRef,
        child: &mut Ext4InodeRef,
        name: &str,
    ) -> Result<usize> {
        // Add a directory entry in the parent directory pointing to the child inode

        // at this point should insert to existing block
        self.dir_add_entry(parent, child, name)?;
        self.write_back_inode_without_csum(parent);

        // If this is the first link. add '.' and '..' entries
        if child.inode.is_dir() {
            // let child_ref = child.clone();
            let new_child_ref = Ext4InodeRef {
                inode_num: child.inode_num,
                inode: child.inode,
            };

            // at this point child need a new block
            // Create "." entry pointing to the child directory itself
            self.dir_add_entry(child, &new_child_ref, ".")?;

            // at this point should insert to existing block
            // Create ".." entry pointing to the parent directory
            self.dir_add_entry(child, parent, "..")?;

            child.inode.set_links_count(2);
            let link_cnt = parent.inode.links_count() + 1;
            parent.inode.set_links_count(link_cnt);

            return Ok(EOK);
        }

        // Increment the link count of the child inode
        let link_cnt = child.inode.links_count() + 1;
        child.inode.set_links_count(link_cnt);

        Ok(EOK)
    }

    /// create a new inode and link it to the parent directory
    ///
    /// Params:
    /// parent: u32 - inode number of the parent directory
    /// name: &str - name of the new file
    /// mode: u16 - file mode
    ///
    /// Returns:
    pub fn create(&self, parent: u32, name: &str, inode_mode: u16) -> Result<Ext4InodeRef> {
        let mut parent_inode_ref = self.get_inode_ref(parent);

        // let mut child_inode_ref = self.create_inode(inode_mode)?;
        let init_child_ref = self.create_inode(inode_mode)?;

        self.write_back_inode_without_csum(&init_child_ref);
        // load new
        let mut child_inode_ref = self.get_inode_ref(init_child_ref.inode_num);

        self.link(&mut parent_inode_ref, &mut child_inode_ref, name)?;

        self.write_back_inode(&mut parent_inode_ref);
        self.write_back_inode(&mut child_inode_ref);

        Ok(child_inode_ref)
    }

    pub fn create_inode(&self, inode_mode: u16) -> Result<Ext4InodeRef> {
        let inode_file_type = match InodeFileType::from_bits(inode_mode) {
            Some(file_type) => file_type,
            None => InodeFileType::S_IFREG,
        };

        let is_dir = inode_file_type == InodeFileType::S_IFDIR;

        // allocate inode
        let inode_num = self.alloc_inode(is_dir)?;

        // initialize inode
        let mut inode = Ext4Inode::default();

        // set mode
        inode.set_mode(inode_mode | 0o777);

        // set extra size
        let inode_size = self.super_block.inode_size();
        let extra_size = self.super_block.extra_size();
        if inode_size > EXT4_GOOD_OLD_INODE_SIZE {
            inode.set_i_extra_isize(extra_size);
        }

        // set extent
        inode.set_flags(EXT4_INODE_FLAG_EXTENTS as u32);
        inode.extent_tree_init();

        let inode_ref = Ext4InodeRef { inode_num, inode };

        Ok(inode_ref)
    }

    /// create a new inode and link it to the parent directory
    ///
    /// Params:
    /// parent: u32 - inode number of the parent directory
    /// name: &str - name of the new file
    /// mode: u16 - file mode
    /// uid: u32 - user id
    /// gid: u32 - group id
    ///
    /// Returns:
    pub fn create_with_attr(
        &self,
        parent: u32,
        name: &str,
        inode_mode: u16,
        uid: u16,
        gid: u16,
    ) -> Result<Ext4InodeRef> {
        let mut parent_inode_ref = self.get_inode_ref(parent);

        // let mut child_inode_ref = self.create_inode(inode_mode)?;
        let mut init_child_ref = self.create_inode(inode_mode)?;

        init_child_ref.inode.set_uid(uid);
        init_child_ref.inode.set_gid(gid);

        self.write_back_inode_without_csum(&init_child_ref);
        // load new
        let mut child_inode_ref = self.get_inode_ref(init_child_ref.inode_num);

        self.link(&mut parent_inode_ref, &mut child_inode_ref, name)?;

        self.write_back_inode(&mut parent_inode_ref);
        self.write_back_inode(&mut child_inode_ref);

        Ok(child_inode_ref)
    }

    /// Read data from a file at a given offset
    ///
    /// Params:
    /// inode: u32 - inode number of the file
    /// offset: usize - offset from where to read
    /// read_buf: &mut [u8] - buffer to read the data into
    ///
    /// Returns:
    /// `Result<usize>` - number of bytes read
    pub fn read_at(&self, inode: u32, offset: usize, read_buf: &mut [u8]) -> Result<usize> {
        self.read_at_u64(inode, offset as u64, read_buf)
    }

    /// Read at a 64-bit byte offset within the file.
    pub fn read_at_u64(&self, inode: u32, offset: u64, read_buf: &mut [u8]) -> Result<usize> {
        if read_buf.is_empty() {
            return Ok(0);
        }

        let inode_ref = self.get_inode_ref(inode);
        let file_size = inode_ref.inode.size();
        if offset >= file_size {
            return Ok(0);
        }

        let read_len = min(read_buf.len() as u64, file_size - offset) as usize;
        let mut iblock = offset / BLOCK_SIZE as u64;
        let mut in_block = (offset % BLOCK_SIZE as u64) as usize;
        let mut read = 0;
        while read < read_len {
            let logical = logical_block(iblock)?;
            let physical = self.get_pblock_idx(&inode_ref, logical)?;
            let data = self
                .block_device
                .read_offset_u64(block_byte_offset(physical));
            let len = min(BLOCK_SIZE - in_block, read_len - read);
            read_buf[read..read + len].copy_from_slice(&data[in_block..in_block + len]);
            read += len;
            iblock += 1;
            in_block = 0;
        }

        Ok(read)
    }

    /// Write data to a file at a given offset
    ///
    /// Params:
    /// inode: u32 - inode number of the file
    /// offset: usize - offset from where to write
    /// write_buf: &[u8] - buffer to write the data from
    ///
    /// Returns:
    /// `Result<usize>` - number of bytes written
    pub fn write_at(&self, inode: u32, offset: usize, write_buf: &[u8]) -> Result<usize> {
        self.write_at_u64(inode, offset as u64, write_buf)
    }

    /// Write at a 64-bit byte offset within the file.
    pub fn write_at_u64(&self, inode: u32, offset: u64, write_buf: &[u8]) -> Result<usize> {
        // write buf is empty, return 0
        let mut write_buf_len = write_buf.len();
        if write_buf_len == 0 {
            log::info!("[Write] Empty write buffer, returning 0");
            return Ok(0);
        }

        let end = match offset.checked_add(write_buf_len as u64) {
            Some(end) => end,
            None => return_errno_with_message!(Errno::EFBIG, "File size too large"),
        };
        logical_block((end - 1) / BLOCK_SIZE as u64)?;

        // get the inode reference
        let mut inode_ref = self.get_inode_ref(inode);

        // Get the file size
        let file_size = inode_ref.inode.size();
        if end > file_size && end > EXT4_MAX_FILE_SIZE {
            return_errno_with_message!(Errno::EFBIG, "File size too large");
        }
        log::trace!(
            "[Write] Starting write - inode: {}, offset: {}, size: {}, current file size: {}",
            inode,
            offset,
            write_buf_len,
            file_size
        );

        // Calculate the start and end block index
        let iblock_start = offset / BLOCK_SIZE as u64;
        let iblock_last = end.div_ceil(BLOCK_SIZE as u64);

        // start block index
        let mut iblk_idx = iblock_start;
        let ifile_blocks = file_size.div_ceil(BLOCK_SIZE as u64);

        if iblock_start > ifile_blocks {
            return_errno_with_message!(Errno::EINVAL, "Writing past the end block is unsupported");
        }

        // Calculate the unaligned size
        let unaligned = (offset % BLOCK_SIZE as u64) as usize;
        if unaligned > 0 {
            log::trace!("[Alignment] Unaligned start: {} bytes", unaligned);
        }

        // Buffer to keep track of written bytes
        let mut written = 0;
        let mut total_blocks = 0;
        let mut new_blocks = 0;

        // Start bgid for block allocation
        let mut start_bgid = 0;

        // Pre-allocate blocks if needed
        let blocks_to_allocate = usize::try_from(iblock_last.saturating_sub(ifile_blocks))
            .expect("write block count does not fit usize");

        if blocks_to_allocate > 0 {
            log::trace!("[Pre-allocation] Allocating {} blocks", blocks_to_allocate);

            // 使用append_inode_pblk_batch进行批量块分配
            let allocated_blocks =
                self.append_inode_pblk_batch(&mut inode_ref, &mut start_bgid, blocks_to_allocate)?;

            // If we couldn't allocate all blocks, adjust the write size
            if allocated_blocks.len() < blocks_to_allocate {
                log::trace!(
                    "[Write] Could only allocate {} out of {} blocks",
                    allocated_blocks.len(),
                    blocks_to_allocate
                );

                // Calculate new write size based on allocated blocks
                let available_blocks = ifile_blocks
                    .checked_add(allocated_blocks.len() as u64)
                    .expect("write block range overflow");
                let available_end = block_byte_offset(available_blocks);
                let adjusted_write_size = available_end.saturating_sub(offset);

                if adjusted_write_size == 0 {
                    log::error!("[Write] No space available for write after block allocation");
                    return_errno_with_message!(
                        Errno::ENOSPC,
                        "No blocks available for write"
                    );
                }

                // Update write size
                write_buf_len = min(write_buf_len as u64, adjusted_write_size) as usize;
                log::trace!(
                    "[Write] Adjusted write size from {} to {} bytes",
                    write_buf.len(),
                    write_buf_len
                );
            }

            new_blocks += allocated_blocks.len();
        }

        // Unaligned write
        if unaligned > 0 && written < write_buf_len {
            let len = min(write_buf_len, BLOCK_SIZE - unaligned);
            log::trace!("[Unaligned Write] Writing {} bytes", len);

            // Get the physical block id
            let pblock_idx = match self.get_pblock_idx(&inode_ref, logical_block(iblk_idx)?) {
                Ok(idx) => idx,
                Err(e) => {
                    log::error!(
                        "[Write] Failed to get physical block for logical block {}: {:?}",
                        iblk_idx,
                        e
                    );
                    return Err(e);
                }
            };
            total_blocks += 1;

            let block_offset = block_byte_offset(pblock_idx);
            let mut block = Block::load_u64(&self.block_device, block_offset);

            block.write_offset(unaligned, &write_buf[..len], len);

            // Verify write
            block.sync_blk_to_disk(&self.block_device);
            let verify_block = Block::load_u64(&self.block_device, block_offset);
            if verify_block.data[unaligned..unaligned + len] != write_buf[..len] {
                log::error!(
                    "[Write] Verification failed for unaligned write at block {}",
                    pblock_idx
                );
                return return_errno_with_message!(Errno::EIO, "Write verification failed");
            }
            drop(block);
            drop(verify_block);

            written += len;
            iblk_idx += 1;
        }

        // Aligned write
        let mut aligned_blocks = 0;
        log::info!(
            "[Aligned Write] Starting aligned writes for {} blocks",
            (write_buf_len - written).div_ceil(BLOCK_SIZE)
        );

        while written < write_buf_len {
            aligned_blocks += 1;

            // Get the physical block id
            let pblock_idx = match self.get_pblock_idx(&inode_ref, logical_block(iblk_idx)?) {
                Ok(idx) => idx,
                Err(e) => {
                    log::error!(
                        "[Write] Failed to get physical block for logical block {}: {:?}",
                        iblk_idx,
                        e
                    );
                    return Err(e);
                }
            };
            total_blocks += 1;

            let block_offset = block_byte_offset(pblock_idx);
            let mut block = Block::load_u64(&self.block_device, block_offset);
            let write_size = min(BLOCK_SIZE, write_buf_len - written);

            block.write_offset(0, &write_buf[written..written + write_size], write_size);

            // Verify write
            block.sync_blk_to_disk(&self.block_device);
            let verify_block = Block::load_u64(&self.block_device, block_offset);
            if verify_block.data[..write_size] != write_buf[written..written + write_size] {
                log::error!(
                    "[Write] Verification failed for aligned write at block {}",
                    pblock_idx
                );
                return return_errno_with_message!(Errno::EIO, "Write verification failed");
            }
            drop(block);
            drop(verify_block);

            written += write_size;
            iblk_idx += 1;

            if aligned_blocks % 1000 == 0 {
                log::trace!(
                    "[Progress] Written {} blocks, {} bytes",
                    aligned_blocks,
                    written
                );
            }
        }

        // Update file size if necessary
        let new_size = offset
            .checked_add(written as u64)
            .expect("validated write range");
        if new_size > file_size {
            log::trace!(
                "[Write] Updating file size from {} to {}",
                file_size,
                new_size
            );

            inode_ref.inode.set_size(new_size);
            self.write_back_inode(&mut inode_ref);

            // Verify file size update
            let verify_inode = self.get_inode_ref(inode);
            if verify_inode.inode.size() != new_size {
                log::error!(
                    "[Write] File size update verification failed: expected {}, got {}",
                    new_size,
                    verify_inode.inode.size()
                );
                return return_errno_with_message!(
                    Errno::EIO,
                    "File size update verification failed"
                );
            }
        }

        log::info!("=== Write Performance Summary ===");
        log::info!(
            "[Blocks] Total blocks: {}, New blocks: {}, Aligned blocks: {}",
            total_blocks,
            new_blocks,
            aligned_blocks
        );
        log::info!("[Bytes] Total written: {}", written);
        log::info!("[File] Final size: {}", inode_ref.inode.size());
        log::info!("=== End of Write Analysis ===");

        Ok(written)
    }

    /// File remove
    ///
    /// Params:
    /// path: file path start from root
    ///
    /// Returns:
    /// `Result<usize>` - status of the operation
    pub fn file_remove(&self, path: &str) -> Result<usize> {
        // start from root
        let mut parent_inode_num = ROOT_INODE;

        let mut nameoff = 0;
        let child_inode = self.generic_open(path, &mut parent_inode_num, false, 0, &mut nameoff)?;

        let mut child_inode_ref = self.get_inode_ref(child_inode);
        let child_link_cnt = child_inode_ref.inode.links_count();
        if child_link_cnt == 1 {
            self.truncate_inode(&mut child_inode_ref, 0)?;
        }

        // get child name
        let mut is_goal = false;
        let p = &path[nameoff as usize..];
        let len = path_check(p, &mut is_goal);

        // load parent
        let mut parent_inode_ref = self.get_inode_ref(parent_inode_num);

        let r = self.unlink(&mut parent_inode_ref, &mut child_inode_ref, &p[..len])?;

        Ok(EOK)
    }

    /// File truncate
    ///
    /// Params:
    /// inode_ref: &mut Ext4InodeRef - inode reference
    /// new_size: u64 - new size of the file
    ///
    /// Returns:
    /// `Result<usize>` - status of the operation
    pub fn truncate_inode(&self, inode_ref: &mut Ext4InodeRef, new_size: u64) -> Result<usize> {
        let old_size = inode_ref.inode.size();

        // grow-via-truncate is unsupported, callers should use write_at instead
        if new_size > old_size {
            return_errno_with_message!(Errno::EINVAL, "truncate_inode cannot grow a file");
        }

        // no-op
        if old_size == new_size {
            return Ok(EOK);
        }

        let block_size = BLOCK_SIZE as u64;
        let new_blocks_cnt = logical_block(new_size.div_ceil(block_size))?;
        let old_blocks_cnt = old_size.div_ceil(block_size);
        if old_blocks_cnt > u64::from(new_blocks_cnt) {
            self.extent_remove_space(inode_ref, new_blocks_cnt, EXT_MAX_BLOCKS)?;
        }

        inode_ref.inode.set_size(new_size);
        self.write_back_inode(inode_ref);

        Ok(EOK)
    }
}

//// Write Performance Analysis
// impl Ext4 {
// /// Write data to a file at a given offset
// ///
// /// Params:
// /// inode: u32 - inode number of the file
// /// offset: usize - offset from where to write
// /// write_buf: &[u8] - buffer to write the data from
// ///
// /// Returns:
// /// `Result<usize>` - number of bytes written
// pub fn write_at(&self, inode: u32, offset: usize, write_buf: &[u8]) -> Result<usize> {
//     let total_start = Instant::now();
//     log::info!("=== Write Performance Analysis ===");
//     log::info!("Write size: {} bytes", write_buf.len());

//     // write buf is empty, return 0
//     let write_buf_len = write_buf.len();
//     if write_buf_len == 0 {
//         return Ok(0);
//     }

//     // get the inode reference
//     let inode_start = Instant::now();
//     let mut inode_ref = self.get_inode_ref(inode);
//     let inode_time = inode_start.elapsed();
//     log::info!("[Time] Get inode: {:.3}ms", inode_time.as_secs_f64() * 1000.0);

//     // Get the file size
//     let file_size = inode_ref.inode.size();

//     // Calculate the start and end block index
//     let iblock_start = offset / BLOCK_SIZE;
//     let iblock_last = (offset + write_buf_len + BLOCK_SIZE - 1) / BLOCK_SIZE;
//     let total_blocks_needed = iblock_last - iblock_start;
//     log::info!("[Blocks] Start block: {}, Last block: {}, Total blocks needed: {}",
//         iblock_start, iblock_last, total_blocks_needed);

//     // start block index
//     let mut iblk_idx = iblock_start;
//     let ifile_blocks = (file_size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;

//     // Calculate the unaligned size
//     let unaligned = offset % BLOCK_SIZE;
//     if unaligned > 0 {
//         log::info!("[Alignment] Unaligned start: {} bytes", unaligned);
//     }

//     // Buffer to keep track of written bytes
//     let mut written = 0;
//     let mut total_blocks = 0;
//     let mut new_blocks = 0;
//     let mut total_alloc_time = Duration::new(0, 0);
//     let mut total_write_time = Duration::new(0, 0);
//     let mut total_sync_time = Duration::new(0, 0);

//     // Start bgid for block allocation
//     let mut start_bgid = 1;

//     // Pre-allocate blocks if needed
//     let blocks_to_allocate = if iblk_idx >= ifile_blocks as usize {
//         total_blocks_needed
//     } else {
//         max(0, total_blocks_needed - (ifile_blocks as usize - iblk_idx))
//     };

//     if blocks_to_allocate > 0 {
//         let prealloc_start = Instant::now();
//         log::info!("[Pre-allocation] Allocating {} blocks", blocks_to_allocate);

//         // Use the new batch allocation function
//         let allocated_blocks = self.balloc_alloc_block_new(&mut inode_ref, &mut start_bgid, blocks_to_allocate)?;

//         // Create a single extent for all allocated blocks
//         if !allocated_blocks.is_empty() {
//             let mut newex = Ext4Extent::default();
//             newex.first_block = iblk_idx as u32;
//             newex.store_pblock(allocated_blocks[0]);
//             newex.block_count = allocated_blocks.len() as u16;
//             self.insert_extent(&mut inode_ref, &mut newex)?;
//         }

//         let prealloc_time = prealloc_start.elapsed();
//         log::info!("[Time] Pre-allocation: {:.3}ms", prealloc_time.as_secs_f64() * 1000.0);
//         new_blocks += blocks_to_allocate;
//     }

//     // Unaligned write
//     if unaligned > 0 {
//         let unaligned_start = Instant::now();
//         let len = min(write_buf_len, BLOCK_SIZE - unaligned);
//         log::info!("[Unaligned Write] Writing {} bytes", len);

//         // Get the physical block id
//         let pblock_start = Instant::now();
//         let pblock_idx = self.get_pblock_idx(&inode_ref, iblk_idx as u32)?;
//         let alloc_time = pblock_start.elapsed();
//         total_alloc_time += alloc_time;
//         total_blocks += 1;

//         let write_start = Instant::now();
//         let mut block = Block::load(self.block_device.clone(), pblock_idx as usize * BLOCK_SIZE);
//         block.write_offset(unaligned, &write_buf[..len], len);
//         let write_time = write_start.elapsed();
//         total_write_time += write_time;

//         let sync_start = Instant::now();
//         block.sync_blk_to_disk(self.block_device.clone());
//         let sync_time = sync_start.elapsed();
//         total_sync_time += sync_time;
//         drop(block);

//         written += len;
//         iblk_idx += 1;

//         let unaligned_time = unaligned_start.elapsed();
//         log::info!("[Time] Total unaligned write: {:.3}ms", unaligned_time.as_secs_f64() * 1000.0);
//     }

//     // Aligned write
//     let aligned_start = Instant::now();
//     let mut aligned_blocks = 0;
//     log::info!("[Aligned Write] Starting aligned writes for {} blocks", (write_buf_len - written + BLOCK_SIZE - 1) / BLOCK_SIZE);

//     while written < write_buf_len {
//         aligned_blocks += 1;

//         // Get the physical block id
//         let pblock_start = Instant::now();
//         let pblock_idx = self.get_pblock_idx(&inode_ref, iblk_idx as u32)?;
//         let alloc_time = pblock_start.elapsed();
//         total_alloc_time += alloc_time;
//         total_blocks += 1;

//         let write_start = Instant::now();
//         let block_offset = pblock_idx as usize * BLOCK_SIZE;
//         let mut block = Block::load(self.block_device.clone(), block_offset);
//         let write_size = min(BLOCK_SIZE, write_buf_len - written);
//         block.write_offset(0, &write_buf[written..written + write_size], write_size);
//         let write_time = write_start.elapsed();
//         total_write_time += write_time;

//         let sync_start = Instant::now();
//         block.sync_blk_to_disk(self.block_device.clone());
//         let sync_time = sync_start.elapsed();
//         total_sync_time += sync_time;
//         drop(block);

//         written += write_size;
//         iblk_idx += 1;

//         if aligned_blocks % 1000 == 0 {
//             log::info!("[Progress] Written {} blocks, {} bytes", aligned_blocks, written);
//         }
//     }

//     let aligned_time = aligned_start.elapsed();
//     log::info!("[Time] Total aligned write: {:.3}ms", aligned_time.as_secs_f64() * 1000.0);

//     // Update file size if necessary
//     let update_start = Instant::now();
//     if offset + written > file_size as usize {
//         inode_ref.inode.set_size((offset + write_buf_len) as u64);
//         self.write_back_inode(&mut inode_ref);
//     }
//     let update_time = update_start.elapsed();
//     log::info!("[Time] Inode update: {:.3}ms", update_time.as_secs_f64() * 1000.0);

//     let total_time = total_start.elapsed();
//     log::info!("=== Write Performance Summary ===");
//     log::info!("[Blocks] Total blocks: {}, New blocks: {}, Aligned blocks: {}",
//         total_blocks, new_blocks, aligned_blocks);
//     log::info!("[Time] Average block allocation: {:.3}ms",
//         (total_alloc_time.as_secs_f64() * 1000.0) / total_blocks as f64);
//     log::info!("[Time] Average block write: {:.3}ms",
//         (total_write_time.as_secs_f64() * 1000.0) / total_blocks as f64);
//     log::info!("[Time] Average block sync: {:.3}ms",
//         (total_sync_time.as_secs_f64() * 1000.0) / total_blocks as f64);
//     log::info!("[Time] Total write time: {:.3}ms", total_time.as_secs_f64() * 1000.0);
//     log::info!("[Speed] Write speed: {:.2} MB/s",
//         (write_buf_len as f64 / 1024.0 / 1024.0) / total_time.as_secs_f64());
//     log::info!("[Efficiency] Write efficiency: {:.2}%",
//         (written as f64 / (total_blocks * BLOCK_SIZE) as f64) * 100.0);
//     log::info!("=== End of Write Analysis ===");

//     Ok(written)
// }
// }
