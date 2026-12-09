// Included only in the disposable CI checkout for the exact-fixture comparison.
#[test]
fn strict_casefold_copy_journal_image() {
    use crate::jbd2::{journal_block_to_physical, read_checked_recovery_superblock};
    use crate::journal_writer::JournalWriter;
    use std::io::Write;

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

    // The successful single transaction goes to independent scratch storage.
    // The read-only planning mount and the public dispatch are separate.
    let target = device(true);
    writer.commit(target.as_ref(), &tx).unwrap();
    assert!(writer.is_healthy());
    let [_, writes, flushes, _] = target.counts();
    assert_eq!((writes, flushes), (18, 4));
    target.writable.store(false, Ordering::SeqCst);
    let reopened = Filesystem::mount_lazy(target.clone()).unwrap();
    assert!(reopened.sb.is_clean() && reopened.csum.enabled);
    assert_eq!(
        reopened.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let journal_after = read_checked_recovery_superblock(&reopened)
        .unwrap()
        .unwrap();
    assert!(journal_after.is_clean());
    assert!(journal_after.uses_csum_v3() && journal_after.uses_64bit());
    assert_eq!(journal_after.uuid, journal_before.uuid);
    assert_eq!(
        journal_after.sequence,
        journal_before.sequence.wrapping_add(1)
    );
    assert_eq!(reopened.lookup_at(parent, name).unwrap(), plan.ino);
    let journaled = target.bytes();
    let differs_from_staged: Vec<_> = journaled
        .chunks_exact(4096)
        .zip(staged.chunks_exact(4096))
        .enumerate()
        .filter_map(|(n, (actual, expected))| (actual != expected).then_some(n as u64))
        .collect();
    assert_eq!(differs_from_staged, journal_blocks);
    for (name, image) in [("staged.img", staged), ("journaled.img", journaled)] {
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
            "parent {parent_ino}, child {}, staged blocks {dirty:?}\n+             journal blocks {journal_blocks:?}, sequence {} -> {}, cursor {}\n+             {writes} writes, {flushes} flushes, RECOVER clear\n",
            plan.ino, journal_before.sequence, journal_after.sequence, journal_after.start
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
