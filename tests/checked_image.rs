#![cfg(unix)]

use ext4_rs::{CheckedError, CheckedExt4, FallibleBlockDevice, WritableBlockDevice};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::process::Command;

struct Disk(File);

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
