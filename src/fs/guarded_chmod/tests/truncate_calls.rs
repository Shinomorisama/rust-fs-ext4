//! Sparse resize by live inode and generation through Rust and C.
use super::*;
use crate::capi::*;
use crate::error::errno::{ENOTSUP, ESTALE};

#[test]
fn sparse_resize_rejects_stale_and_overlapping_handles_before_effects() {
    const SIZE: u64 = 5123;
    let (dev, fs, ino, _) = with_clock();
    let before = dev.bytes();
    let generation = fs.stat_ino(ino).unwrap().generation;
    let live = InodeRef::new(ino, generation);
    let stale_generation = generation - 1;
    dev.reset();

    assert!(matches!(
        fs.apply_truncate_ino(InodeRef::new(ino, stale_generation), SIZE),
        Err(Error::Stale)
    ));
    assert_eq!(dev.counts()[1..3], [0, 0], "stale Rust resize wrote");
    let fs = with_test_mount(fs, |handle, fs| {
        assert_eq!(
            unsafe { fs_ext4_truncate_ino(handle, ino, stale_generation, SIZE) },
            -1
        );
        assert_eq!(fs_ext4_last_errno(), ESTALE);
        assert_eq!(dev.counts()[1..3], [0, 0], "stale C resize wrote");
        assert!(dev.bytes() == before);

        dev.reset();
        let held = fs.chmod_operation().unwrap();
        assert!(matches!(
            fs.apply_truncate_ino(live, SIZE),
            Err(Error::Unsupported(_))
        ));
        assert_eq!(
            unsafe { fs_ext4_truncate_ino(handle, ino, generation, SIZE) },
            -1
        );
        assert_eq!(fs_ext4_last_errno(), ENOTSUP);
        assert_eq!(dev.counts(), [0; 4]);
        drop(held);

        assert_eq!(
            unsafe { fs_ext4_truncate_ino(handle, ino, generation, SIZE) },
            0
        );
        assert_eq!(fs_ext4_last_errno(), 0);
        let grown = fs.stat_ino(live).unwrap();
        assert_eq!((grown.size, grown.blocks, grown.links_count), (SIZE, 0, 1));
    });
    fs.finish().unwrap();
    let reopened = Filesystem::mount_lazy(dev).unwrap();
    let mut data = vec![0xff; SIZE as usize + 1];
    assert_eq!(
        reopened.read_ino(live, 0, &mut data).unwrap(),
        SIZE as usize
    );
    assert!(data[..SIZE as usize].iter().all(|&byte| byte == 0));
    assert_eq!(data[SIZE as usize], 0xff);
}
