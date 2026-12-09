// Included only in the disposable CI checkout for the exact-fixture comparison.
#[test]
fn strict_casefold_copy_interrupted_image() {
    use crate::jbd2::{journal_block_to_physical, read_checked_recovery_superblock};
    use crate::journal_writer::JournalWriter;
    use std::io::Write;

    const STOP: &str = "stop at the selected journal boundary";

    struct StopAfterFlush<'a> {
        device: &'a Device,
        flushes: usize,
        next_offset: u64,
    }

    impl BlockDevice for StopAfterFlush<'_> {
        fn read_at(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
            self.device.read_at(offset, bytes)
        }

        fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
            if self.device.counts()[2] == self.flushes {
                assert_eq!((offset, bytes.len()), (self.next_offset, 4096));
                return Err(std::io::Error::other(STOP).into());
            }
            self.device.write_at(offset, bytes)
        }

        fn flush(&self) -> Result<()> {
            self.device.flush()
        }

        fn size_bytes(&self) -> u64 {
            self.device.size_bytes()
        }

        fn is_writable(&self) -> bool {
            true
        }
    }

    let dir = std::path::Path::new("tmp/strict-casefold-copy");
    let input = dir.join("input.img");
    let original = std::fs::read(&input).unwrap();
    assert_eq!(original.len(), 64 * 1024 * 1024);
    let device = |writable| {
        Arc::new(Device {
            bytes: Mutex::new(original.clone()),
            calls: std::array::from_fn(|_| AtomicUsize::new(0)),
            fail_write: AtomicUsize::new(0),
            fail_flush: AtomicUsize::new(0),
            panic_flush: AtomicUsize::new(0),
            writable: AtomicBool::new(writable),
        })
    };
    let dev = device(false);
    let fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(fs.sb.is_clean() && fs.csum.enabled);
    assert_eq!((fs.sb.block_size(), fs.sb.desc_size), (4096, 64));
    assert_ne!(
        fs.sb.feature_incompat & features::Incompat::CASEFOLD.bits(),
        0
    );
    assert_eq!(
        fs.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );

    let context = fs.chmod_operation().unwrap();
    let stamp = context.operation.stamp().unwrap();
    let parent_ino = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let (parent_inode, _) = fs.read_inode_verified(parent_ino).unwrap();
    let parent = InodeRef::new(parent_ino, parent_inode.generation);
    assert_eq!(parent_ino, 13);
    assert_eq!(
        fs.linear_create_data_block(&parent_inode).unwrap(),
        Some(2058)
    );
    let name = b"Copy-Probe.bin";
    let plan = fs.plan_create_at(parent, name, 0o644).unwrap();
    assert_eq!(plan.ino, 1021);
    fs.validate_linear_create_entries(&context, parent, name, &plan)
        .unwrap();
    fs.validate_create_inode_allocation(&plan.buf, plan.ino)
        .unwrap();
    fs.validate_create_superblock_debit(&plan.buf).unwrap();
    let (child, _) = fs.buffered_inode_verified(&plan.buf, plan.ino).unwrap();
    assert!(child.is_file() && child.has_extents());
    assert_eq!((child.size, child.blocks, child.links_count), (0, 0, 1));
    let dirty: Vec<_> = plan.buf.dirty.keys().copied().collect();
    assert_eq!(dirty, [0, 1, 3, 4, 67, 2058]);

    let journal_before = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert!(journal_before.is_clean());
    assert!(journal_before.uses_csum_v3() && journal_before.uses_64bit());
    let journal_inode = fs.read_inode_verified(fs.sb.journal_inode).unwrap().0;
    let mut writer = JournalWriter::open(&fs).unwrap().unwrap();
    let mut tx = writer.begin();
    let mut staged = original.clone();
    for (block, bytes) in plan.buf.dirty {
        let offset = usize::try_from(block * 4096).unwrap();
        staged[offset..offset + 4096].copy_from_slice(&bytes);
        tx.add_write(block, bytes).unwrap();
    }
    let logged = tx.commit_for(&journal_before).unwrap().len();
    assert_eq!(logged, 8);
    let journal_blocks: Vec<_> = (0..=logged as u64)
        .map(|logical| {
            journal_block_to_physical(&fs, &journal_inode, logical)
                .unwrap()
                .unwrap()
        })
        .collect();
    assert!(journal_blocks.iter().all(|block| !dirty.contains(block)));

    let unpublished = std::env::var_os("FS_EXT4_STOP_BEFORE_PUBLICATION").is_some();
    let target = device(true);
    let boundary = StopAfterFlush {
        device: target.as_ref(),
        flushes: if unpublished { 1 } else { 2 },
        next_offset: if unpublished {
            journal_blocks[0] * 4096
        } else {
            0
        },
    };
    let error = writer.commit(&boundary, &tx).unwrap_err();
    assert!(matches!(
        error,
        Error::Io(error) if error.to_string() == STOP
    ));
    assert!(!writer.is_healthy());
    let [_, writes, flushes, _] = target.counts();
    assert_eq!((writes, flushes), (8 + boundary.flushes, boundary.flushes));
    target.writable.store(false, Ordering::SeqCst);
    let reopened = Filesystem::mount_lazy(target.clone()).unwrap();
    assert_ne!(
        reopened.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let pending = read_checked_recovery_superblock(&reopened)
        .unwrap()
        .unwrap();
    assert_eq!(
        (pending.start, pending.sequence),
        (u32::from(!unpublished), journal_before.sequence)
    );
    assert!(pending.uses_csum_v3() && pending.uses_64bit());
    assert_eq!(pending.uuid, journal_before.uuid);
    let mut from_payload = pending.clone();
    if unpublished {
        let replay = crate::journal::walk(&reopened, &pending).unwrap();
        assert!(replay.writes.is_empty() && replay.revokes.is_empty());
        assert_eq!(replay.next_sequence, None);
        // Inspect the durable payload through an in-memory cursor. The image
        // retains its clean cursor and exposes no writes to real replay.
        from_payload.start = 1;
    }
    let replay = crate::journal::walk(&reopened, &from_payload).unwrap();
    assert_eq!(replay.last_commit, pending.sequence);
    assert!(replay.revokes.is_empty());
    let destinations: Vec<_> = replay.writes.iter().map(|write| write.fs_block).collect();
    assert_eq!(destinations, dirty);
    for write in replay.writes {
        let block = journal_block_to_physical(&fs, &journal_inode, write.journal_block)
            .unwrap()
            .unwrap();
        let mut logged = reopened.read_block(block).unwrap();
        if write.flags & crate::journal::TAG_ESCAPED != 0 {
            logged[..4].copy_from_slice(&crate::jbd2::JBD2_MAGIC_NUMBER.to_be_bytes());
        }
        let offset = usize::try_from(write.fs_block * 4096).unwrap();
        let mut expected = staged[offset..offset + 4096].to_vec();
        if write.fs_block == 0 {
            crate::journal_apply::set_needs_recovery_in(&mut expected[1024..2048], true);
        }
        assert!(logged == expected);
    }

    let interrupted = target.bytes();
    let mut marked = original.clone();
    crate::journal_apply::set_needs_recovery_in(&mut marked[1024..2048], true);
    let modified: Vec<_> = interrupted
        .chunks_exact(4096)
        .zip(marked.chunks_exact(4096))
        .enumerate()
        .filter_map(|(n, (actual, expected))| (actual != expected).then_some(n as u64))
        .collect();
    assert_eq!(modified, &journal_blocks[usize::from(unpublished)..]);
    for (name, image) in [("staged.img", staged), ("interrupted.img", interrupted)] {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(name))
            .unwrap();
        file.write_all(&image).unwrap();
        file.sync_all().unwrap();
    }
    std::fs::write(
        dir.join("journal-plan.txt"),
        format!(
            "parent {parent_ino}, child {}, staged blocks {dirty:?}\n\
             journal blocks {journal_blocks:?}, sequence {}, cursor {}\n\
             {writes} writes, {flushes} flushes, RECOVER set, no home-block writes\n",
            plan.ino, pending.sequence, pending.start
        ),
    )
    .unwrap();
    context.operation.check(stamp).unwrap();
    drop(context);
    drop(fs);
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
    assert!(std::fs::read(input).unwrap() == original);
}
