

# An os independent rust ext4 file system

[![Crates.io Version](https://img.shields.io/crates/v/ext4_rs)](https://crates.io/crates/ext4_rs)
[![Crates.io License](https://img.shields.io/crates/l/ext4_rs)](LICENSE)
[![docs.rs](https://img.shields.io/docsrs/ext4_rs)](https://docs.rs/ext4_rs)

## env
wsl2 ubuntu22.04

rust version nightly-2024-06-01

rustc 1.80.0-nightly (ada5e2c7b 2024-05-31)

mkfs.ext4 1.46.5 (30-Dec-2021) 

For small images, the newer mkfs.ext4 uses a 512-byte block size. Use **mkfs.ext4 -b 4096** to set a 4096-byte block size.

## run example
> Note: The example script requires `sudo` privileges to mount the ext4 disk image.
```sh
git clone https://github.com/yuoo655/ext4_rs.git
sh run.sh
```
## fuse example
```
git clone https://github.com/yuoo655/ext4libtest.git
cd ext4libtest
sh gen_img.sh
# cargo run /path/to/mountpoint
cargo run ./foo/
```
# features

| 操作         |支持情况| 
|--------------|------|
| mount        | ✅   |
| open         | ✅   |
| close        | ✅   |
| lsdir        | ✅   |
| mkdir        | ✅   |
| read_file    | ✅   |
| read_link    | ✅   |
| create_file  | ✅   |
| write_file   | ✅   |
| link         | ✅   |
| unlink       | ✅   |
| file_truncate| ✅   |
| file_remove  | ✅   |
| umount       | ✅   |
| dir_remove   | ✅   |



# how to use 

## Checked I/O (opt-in)

The legacy `BlockDevice` and `Ext4::open` are unchanged. For fallible I/O, implement
`FallibleBlockDevice` with the backing storage's byte length and exact reads at
filesystem-relative `u64` byte offsets. Then use `CheckedExt4::open(device)` and
`read_at(inode, offset, &mut buf)` for existing extent-backed regular files. Errors
from the device are returned as `CheckedError::Io(error)`. Reads stop at EOF and
return zeros for filesystem holes and unwritten extents, not for failed I/O.

Use `lookup_path("/local/tmp/mantos/fixture.bin")` to resolve an absolute path to
an inode for `read_at`. Lookup accepts literal filename bytes (including non-UTF-8),
rejects empty, `.` and `..` components, and never follows symlinks. It supports
linear extent-backed directories, not indexed directories, and bounds each lookup
to a 4096-byte path and 4096 directory blocks in total.

The checked API accepts clean, dynamic-revision ext4 with 4 KiB blocks and supported
features. It validates the superblock and geometry on open and checks the metadata
it traverses on access, including CRC32C when enabled. Legacy `uninit_bg` volumes
(including the Android DATA feature set) use CRC16 group descriptors instead;
uninitialized inode groups are not read, and this feature doesn't checksum file
data, inode bitmaps, or directory blocks. Clean journaled volumes can be read;
dirty, recovery-required, and unsupported volumes are rejected. This is not a
filesystem checker or a journal implementation.

To overwrite existing data, also implement `WritableBlockDevice` and explicitly
use `CheckedExt4::open_writable(device)`. Writes require a clean, consistent,
non-journaled volume with metadata checksums, without `uninit_bg`, and exclusive
access to its backing storage. `write_at(inode, offset, data)` only overwrites initialized extents within
EOF; it does not allocate, resize, change timestamps, or update metadata. It rejects
immutable, append-only and set-ID files. Rejected ranges are checked before writes
begin, but an I/O failure can leave a partial write. There is no rollback, crash
atomicity, or implicit flush. Keep the backing volume offline and do not modify it
through another handle while using either checked mode.

## impl BlockDevice Trait

Device offsets are filesystem-relative byte positions, not indexes into a memory buffer.
Existing `usize` implementations still work for ranges they can represent. To support
larger images on 32-bit targets, override both `u64` methods as shown below. The default
implementations panic for out-of-range requests rather than truncating them. Use
`Ext4::read_at_u64` and `Ext4::write_at_u64` for large offsets within a file.

```rust
#[derive(Debug)]
pub struct Disk {}

impl BlockDevice for Disk {
    fn read_offset(&self, offset: usize) -> Vec<u8> {
        self.read_offset_u64(offset as u64)
    }

    fn write_offset(&self, offset: usize, data: &[u8]) {
        self.write_offset_u64(offset as u64, data);
    }

    fn read_offset_u64(&self, offset: u64) -> Vec<u8> {
        use std::fs::OpenOptions;
        use std::io::{Read, Seek};
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("ex4.img")
            .unwrap();
        let mut buf = vec![0u8; BLOCK_SIZE];
        file.seek(std::io::SeekFrom::Start(offset)).unwrap();
        file.read_exact(&mut buf).unwrap();

        buf
    }

    fn write_offset_u64(&self, offset: u64, data: &[u8]) {
        use std::fs::OpenOptions;
        use std::io::{Seek, Write};
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("ex4.img")
            .unwrap();

        file.seek(std::io::SeekFrom::Start(offset)).unwrap();
        file.write_all(data).unwrap();
    }
}

```

## open ext4

```rust
let disk = Arc::new(Disk {});
let ext4 = Ext4::open(disk);
```

### read regular file
```rust
let path = "test_files/0.txt";
let mut read_buf = vec![0u8;  READ_SIZE as usize];
let child_inode = ext4.generic_open(path, &mut 2, false, 0, &mut 0).unwrap();
// 1G
let mut data = vec![0u8; 0x100000 * 1024 as usize];
let read_data = ext4.read_at(child_inode, 0 as usize, &mut data);
log::info!("read data  {:?}", &data[..10]);
```

### read link
```rust
let path = "test_files/linktest";
let mut read_buf = vec![0u8;  READ_SIZE as usize];
// 2 is root inode
let child_inode = ext4.generic_open(path, &mut 2, false, 0, &mut 0).unwrap();
let mut data = vec![0u8; 0x100000 * 1024 as usize];
let read_data = ext4.read_at(child_inode, 0 as usize, &mut data);
log::info!("read data  {:?}", &data[..10]);
```

### mkdir
```rust    
for i in 0..10 {
    let path = format!("dirtest{}", i);
    let path = path.as_str();
    let r = ext4.dir_mk(&path);
    assert!(r.is_ok(), "dir make error {:?}", r.err());
}
let path = "dir1/dir2/dir3/dir4/dir5/dir6";
let r = ext4.dir_mk(&path);
assert!(r.is_ok(), "dir make error {:?}", r.err());
```

### file write test
```rust
// file create/write
let inode_mode = InodeFileType::S_IFREG.bits();
let inode_ref = ext4.create(ROOT_INODE, "512M.txt", inode_mode).unwrap();

const WRITE_SIZE: usize = (0x100000 * 512);
let write_buf = vec![0x41 as u8; WRITE_SIZE];
let r = ext4.write_at(inode_ref.inode_num, 0, &write_buf);
```


### ls
```rust
let entries = ext4.dir_get_entries(ROOT_INODE);
log::info!("dir ls root");
for entry in entries {
    log::info!("{:?}", entry.get_name());
}
```

### file remove
```rust
let path = "test_files/file_to_remove";
let r = ext4.file_remove(&path);
```

### dir remove
```rust
let path = "dir_to_remove";
let r = ext4.dir_remove(ROOT_INODE, &path);
```


# known bugs
1. ~~ext4_valid_extent check fails in linux due to block allocation using system reserved blocks.~~ (Fixed: Block allocator now checks for system reserved blocks before allocation)

2. ~~extent block checksum not set~~ (Fixed: Added support for computing and setting extent block checksums)
