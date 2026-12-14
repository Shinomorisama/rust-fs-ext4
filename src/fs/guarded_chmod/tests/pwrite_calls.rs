//! Positional write through the live inode used by the copy callback.
use super::*;
use crate::capi::*;
use crate::error::errno::{ENOTSUP, ESTALE};

#[test]
fn sparse_copy_write_checks_the_handle_before_effects() {
    let (dev, fs, ino, _) = with_clock();
    let payload: Vec<u8> = (0..5123).map(|i| ((i * 29 + 7) % 256) as u8).collect();
    let size = payload.len() as u64;
    let generation = fs.stat_ino(ino).unwrap().generation;
    let live = InodeRef::new(ino, generation);
    let stale = InodeRef::new(ino, generation - 1);
    let before = dev.bytes();
    dev.reset();

    assert!(matches!(
        fs.apply_pwrite_ino(stale, 0, &payload),
        Err(Error::Stale)
    ));
    assert_eq!(
        dev.counts()[1..3],
        [0, 0],
        "stale Rust write touched the device"
    );
    let fs = with_test_mount(fs, |handle, fs| {
        let write = |generation| unsafe {
            fs_ext4_pwrite_ino(handle, ino, generation, payload.as_ptr().cast(), size, 0)
        };
        assert_eq!(write(generation - 1), -1);
        assert_eq!(fs_ext4_last_errno(), ESTALE);
        assert_eq!(fs.apply_pwrite_ino(live, u64::MAX, &[]).unwrap(), 0);
        assert_eq!(dev.counts()[1..3], [0, 0]);
        assert!(dev.bytes() == before);

        dev.reset();
        let held = fs.chmod_operation().unwrap();
        assert!(matches!(
            fs.apply_pwrite_ino(live, 0, &payload),
            Err(Error::Unsupported(_))
        ));
        assert_eq!(write(generation), -1);
        assert_eq!(fs_ext4_last_errno(), ENOTSUP);
        assert_eq!(dev.counts(), [0; 4]);
        drop(held);
    });
    fs.apply_truncate_ino(live, size).unwrap();
    fs.finish().unwrap();

    let fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(fs.sb.is_clean());
    let fs = with_test_mount(fs, |handle, fs| {
        assert_eq!(fs.stat_ino(live).unwrap().blocks, 0);
        assert_eq!(
            unsafe {
                fs_ext4_pwrite_ino(handle, ino, generation, payload.as_ptr().cast(), size, 0)
            },
            size as i64
        );
        assert_eq!(fs_ext4_last_errno(), 0);
        assert!(!Superblock::read(dev.as_ref()).unwrap().is_clean());
        let written = fs.stat_ino(live).unwrap();
        assert_eq!(
            (written.size, written.blocks, written.links_count),
            (size, 16, 1)
        );
    });
    fs.finish().unwrap();
    let reopened = Filesystem::mount_lazy(dev).unwrap();
    assert!(reopened.sb.is_clean());
    let mut data = vec![0; payload.len() + 1];
    assert_eq!(
        reopened.read_ino(live, 0, &mut data).unwrap(),
        payload.len()
    );
    assert_eq!(data[..payload.len()], payload);
}
