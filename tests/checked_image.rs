#![cfg(unix)]

use ext4_rs::{BlockDevice, CheckedError, CheckedExt4, Ext4, FallibleBlockDevice, WritableBlockDevice, BLOCK_SIZE};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::process::Command;
use std::sync::Arc;

struct Disk(File);

impl BlockDevice for Disk {
    fn read_offset(&self, offset: usize) -> Vec<u8> {
        let mut bytes = vec![0; BLOCK_SIZE];
        self.0.read_exact_at(&mut bytes, offset as u64).unwrap();
        bytes
    }

    fn write_offset(&self, _: usize, _: &[u8]) {
        panic!("unexpected write during legacy lookup");
    }
}

impl FallibleBlockDevice for Disk {
    type Error = io::Error;

    fn size_bytes(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(buf, offset)
    }
}

impl WritableBlockDevice for Disk {
    fn write_all_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.0.write_all_at(data, offset)
    }
}

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(out.status.success(), "{program} {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore = "requires mke2fs, debugfs and e2fsck"]
fn e2fsprogs_interoperability() {
    let work = format!("target/checked-image-{}", std::process::id());
    fs::create_dir(&work).unwrap();
    struct Cleanup<'a>(&'a str);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0);
        }
    }
    let _cleanup = Cleanup(&work);
    let path = format!("{work}/fs.img");
    let source = format!("{work}/source");
    let exported = format!("{work}/exported");
    let payload: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
    fs::write(&source, &payload).unwrap();

    for (features, writable) in [
        ("", false),
        ("^has_journal", true),
        ("^has_journal,^64bit,^metadata_csum_seed", true),
    ] {
        File::create(&path)
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
        let mut args = vec!["-q", "-F", "-t", "ext4", "-b", "4096"];
        if !features.is_empty() {
            args.extend(["-O", features]);
        }
        args.push(&path);
        run("mke2fs", &args);
        run(
            "debugfs",
            &["-w", "-R", &format!("write {source} /payload"), &path],
        );
        let stat = run("debugfs", &["-R", "stat /payload", &path]);
        let ino = stat.split_whitespace().nth(1).unwrap().parse().unwrap();

        let dev = || {
            Disk(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap(),
            )
        };
        let fs = CheckedExt4::open(dev()).unwrap();
        assert_eq!(fs.lookup_path("/payload").unwrap(), ino);
        let legacy = Ext4::open(Arc::new(dev()));
        assert_eq!(legacy.ext4_file_open("/payload", "r").unwrap(), ino);
        assert!(legacy.ext4_file_open("/missing", "r").is_err());
        let mut buf = [0; 8192];
        assert_eq!(fs.read_at(ino, 0, &mut buf).unwrap(), buf.len());
        assert_eq!(buf.as_slice(), payload);
        drop(fs);

        if writable {
            let mut fs = CheckedExt4::open_writable(dev()).unwrap();
            let replacement = [41, 42, 43];
            assert_eq!(fs.write_at(ino, 4095, &replacement).unwrap(), 3);
            fs.into_device().0.sync_all().unwrap();
            run("e2fsck", &["-fn", &path]);
            run(
                "debugfs",
                &["-R", &format!("dump /payload {exported}"), &path],
            );
            let mut expected = payload.clone();
            expected[4095..4098].copy_from_slice(&replacement);
            assert_eq!(fs::read(&exported).unwrap(), expected);
        } else {
            assert!(matches!(
                CheckedExt4::open_writable(dev()),
                Err(CheckedError::UnsupportedWrite)
            ));
            run("debugfs", &["-w", "-R", "feature needs_recovery", &path]);
            assert!(matches!(
                CheckedExt4::open(dev()),
                Err(CheckedError::RecoveryRequired)
            ));
        }
    }
}

#[test]
#[ignore = "requires mke2fs, debugfs, dumpe2fs and e2fsck"]
fn android_data_feature_set() {
    let work = format!("target/checked-android-{}", std::process::id());
    fs::create_dir(&work).unwrap();
    struct Cleanup<'a>(&'a str);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0);
        }
    }
    let _cleanup = Cleanup(&work);
    let path = format!("{work}/data.img");
    let source = format!("{work}/fixture");
    let payload: Vec<u8> = (0..10037).map(|i| (i % 251) as u8).collect();
    fs::write(&source, &payload).unwrap();
    let fixture = "/local/tmp/mantos/fixture.bin";
    let exact =
        "has_journal,ext_attr,resize_inode,filetype,extent,sparse_super,large_file,uninit_bg";

    for wide in [false, true] {
        File::create(&path)
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
        let mkfs_features = if wide {
            format!("none,{exact},64bit")
        } else {
            format!("none,{exact}")
        };
        run(
            "mke2fs",
            &[
                "-q",
                "-F",
                "-t",
                "ext4",
                "-b",
                "4096",
                "-I",
                "256",
                "-g",
                "1024",
                "-O",
                &mkfs_features,
                &path,
            ],
        );
        let header = run("dumpe2fs", &["-h", &path]);
        let enabled = header
            .lines()
            .find_map(|line| line.strip_prefix("Filesystem features:"))
            .unwrap();
        let mut expected: Vec<_> = exact.split(',').chain(wide.then_some("64bit")).collect();
        let mut actual: Vec<_> = enabled.split_whitespace().collect();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        for dir in ["/local", "/local/tmp", "/local/tmp/mantos"] {
            run("debugfs", &["-w", "-R", &format!("mkdir {dir}"), &path]);
        }
        run(
            "debugfs",
            &["-w", "-R", &format!("write {source} {fixture}"), &path],
        );
        run(
            "debugfs",
            &["-w", "-R", &format!("symlink /link {fixture}"), &path],
        );
        run("e2fsck", &["-fn", &path]);

        let stat = run("debugfs", &["-R", &format!("stat {fixture}"), &path]);
        let expected_ino = stat.split_whitespace().nth(1).unwrap().parse().unwrap();
        let disk = || {
            Disk(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap(),
            )
        };
        let fs = CheckedExt4::open(disk()).unwrap();
        let ino = fs.lookup_path(fixture).unwrap();
        assert_eq!(ino, expected_ino);
        let mut bytes = vec![0; payload.len() + 1];
        assert_eq!(fs.read_at(ino, 0, &mut bytes).unwrap(), payload.len());
        assert_eq!(&bytes[..payload.len()], payload);
        assert!(matches!(
            fs.lookup_path("/local/tmp/mantos/absent"),
            Err(CheckedError::NotFound)
        ));
        assert!(matches!(
            fs.lookup_path("/link"),
            Err(CheckedError::UnsupportedInode)
        ));
        assert!(matches!(
            fs.lookup_path("/link/fixture.bin"),
            Err(CheckedError::UnsupportedInode)
        ));
        assert!(matches!(
            fs.lookup_path("/local/tmp"),
            Err(CheckedError::UnsupportedInode)
        ));
        assert!(matches!(
            fs.read_at(2, 0, &mut []),
            Err(CheckedError::NotFound)
        ));

        let mut count = [0; 4];
        fs.into_device()
            .0
            .read_exact_at(&mut count, 1024 + 0x28)
            .unwrap();
        let inodes_per_group = u32::from_le_bytes(count);
        let desc_size = if wide { 64 } else { 32 };
        let dev = disk();
        let (group, desc_pos) = (1..8)
            .find_map(|group| {
                let pos = 4096 + u64::from(group as u32) * desc_size;
                let mut flags = [0; 2];
                dev.0.read_exact_at(&mut flags, pos + 18).unwrap();
                (flags[0] & 1 != 0).then_some((group, pos))
            })
            .expect("image should contain an uninitialized inode group");
        let fs = CheckedExt4::open(disk()).unwrap();
        assert!(matches!(
            fs.read_at(group * inodes_per_group + 1, 0, &mut []),
            Err(CheckedError::NotFound)
        ));
        drop(fs);
        let corrupt_pos = desc_pos + if wide { 50 } else { 28 };
        let mut original = [0];
        dev.0.read_exact_at(&mut original, corrupt_pos).unwrap();
        dev.0.write_all_at(&[original[0] ^ 1], corrupt_pos).unwrap();
        let fs = CheckedExt4::open(disk()).unwrap();
        assert!(matches!(
            fs.read_at(group * inodes_per_group + 1, 0, &mut []),
            Err(CheckedError::InvalidMetadata)
        ));
        drop(fs);
        dev.0.write_all_at(&original, corrupt_pos).unwrap();

        assert!(matches!(
            CheckedExt4::open_writable(disk()),
            Err(CheckedError::UnsupportedWrite)
        ));
        run("debugfs", &["-w", "-R", "feature needs_recovery", &path]);
        assert!(matches!(
            CheckedExt4::open(disk()),
            Err(CheckedError::RecoveryRequired)
        ));
        run(
            "debugfs",
            &["-w", "-R", "feature ^needs_recovery ^has_journal", &path],
        );
        assert!(CheckedExt4::open(disk()).is_ok());
        assert!(matches!(
            CheckedExt4::open_writable(disk()),
            Err(CheckedError::UnsupportedWrite)
        ));
    }
}
