// Included only in the disposable CI checkout for the exact-fixture comparison.
#[test]
fn strict_casefold_copy_plan_image() {
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    let dir = std::path::Path::new("tmp/strict-casefold-copy");
    let input = dir.join("input.img");
    let original = std::fs::read(&input).unwrap();
    assert_eq!(original.len(), 64 * 1024 * 1024);
    let dev = Arc::new(Device {
        bytes: Mutex::new(original.clone()),
        calls: std::array::from_fn(|_| AtomicUsize::new(0)),
        fail_write: AtomicUsize::new(0),
        fail_flush: AtomicUsize::new(0),
        panic_flush: AtomicUsize::new(0),
        writable: AtomicBool::new(false),
    });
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

    // Materialize the verified plan in a new test file, as for staged index
    // insertion. No commit or journal path is used on the read-only mount.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join("staged.img"))
        .unwrap();
    file.write_all(&original).unwrap();
    for (block, bytes) in plan.buf.dirty {
        assert_eq!(bytes.len(), 4096);
        file.write_all_at(&bytes, block * 4096).unwrap();
    }
    file.sync_all().unwrap();
    std::fs::write(
        dir.join("staged-plan.txt"),
        format!(
            "parent {parent_ino}, child {}, staged blocks {dirty:?}\n",
            plan.ino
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
