// Included in a scratch checkout for the verified Linux post-create image.
#[test]
fn strict_casefold_content_plan_and_optional_checkpoint() {
    use crate::extent::{Extent, ExtentHeader};

    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the verified empty-file image");
    let original = std::fs::read(fixture).unwrap();
    let dev = strict_content_device(&original, false);
    let fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(fs.sb.is_clean() && fs.csum.enabled);
    assert_eq!((fs.sb.block_size(), fs.sb.desc_size), (4096, 64));
    assert_eq!(fs.sb.block_group_count(), 1);
    assert_eq!(
        fs.sb.casefold_encoding().unwrap(),
        Some(crate::superblock::CasefoldEncoding::Utf8_12_1 { strict: true })
    );
    let parent = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let original_entry = fs.lookup_entry_at(parent, b"Copy-Probe.bin").unwrap();
    let alias = fs.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    let ino = alias.inode;
    assert_eq!(original_entry.inode, ino);
    assert_eq!(alias.name, b"Copy-Probe.bin");

    let (inode, raw) = fs.read_inode_verified(ino).unwrap();
    assert!(inode.is_file() && inode.has_extents());
    assert_eq!((inode.size, inode.blocks, inode.links_count), (0, 0, 1));
    let generation = inode.generation;
    let grown = plan_strict_content_grow(&fs, &original, ino, &inode, raw.clone());
    // The first 4 KiB of COPY_PAYLOAD in tests/c_smoke/winfsp_checked.py.
    let payload: Vec<_> = (0..4096).map(|i| ((i * 29 + 7) % 256) as u8).collect();
    let (buf, size) = fs
        .stage_pwrite_chunk(ino, inode, raw, 0, 4096, &payload)
        .unwrap();
    let (staged, _) = fs.buffered_inode_verified(&buf, ino).unwrap();
    assert!(staged.is_file() && staged.has_extents());
    assert_eq!(
        (size, staged.size, staged.blocks, staged.links_count),
        (4096, 4096, 8, 1)
    );
    assert_eq!(staged.generation, generation);
    let header = ExtentHeader::parse(&staged.block).unwrap();
    assert_eq!((header.depth, header.entries), (0, 1));
    let extent = Extent::parse(&staged.block[12..]).unwrap();
    assert_eq!(
        (extent.logical_block, extent.length, extent.uninitialized),
        (0, 1, false)
    );
    let physical = extent.physical_block;
    assert_eq!(buf.dirty[&physical], payload);

    let staged_sb = Superblock::parse(buf.dirty[&0][1024..2048].to_vec()).unwrap();
    assert!(fs.csum.verify_superblock(&staged_sb.raw));
    assert_eq!(
        (fs.sb.free_blocks_count, staged_sb.free_blocks_count),
        (13_304, 13_303)
    );
    assert_eq!(
        (fs.sb.free_inodes_count, staged_sb.free_inodes_count),
        (15_363, 15_363)
    );
    let (table, offset) = fs.sb.descriptor_location(0);
    let descriptor = &buf.dirty[&table][offset..offset + 64];
    assert!(fs.csum.verify_bgd(0, descriptor, 64));
    let group = BlockGroupDescriptor::parse(descriptor, 64).unwrap();
    let live_group = &fs.groups[0];
    assert_eq!(group.free_blocks_count + 1, live_group.free_blocks_count);
    assert_eq!(group.free_inodes_count, live_group.free_inodes_count);
    assert_eq!(group.block_bitmap, live_group.block_bitmap);
    let mut bitmap = fs.read_block(group.block_bitmap).unwrap();
    assert!(physical < fs.sb.blocks_count);
    let bit = (physical - u64::from(fs.sb.first_data_block)) as u32;
    assert!(!crate::alloc::bit_is_set(&bitmap, bit));
    bitmap[bit as usize / 8] |= 1 << (bit % 8);
    assert_eq!(buf.dirty[&group.block_bitmap], bitmap);
    let coverage = (fs.sb.blocks_per_group as usize).div_ceil(8);
    assert_eq!(
        crate::checksum::linux_crc32c(fs.csum.seed, &bitmap[..coverage]),
        group.block_bitmap_csum
    );
    let (inode_block, inode_offset) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
    let mut expected = [0, table, group.block_bitmap, inode_block, physical];
    expected.sort_unstable();
    assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), expected);
    let inode_offset = inode_offset as usize;
    let inode_end = inode_offset + usize::from(fs.sb.inode_size);
    let live_block = fs.read_block(inode_block).unwrap();
    assert_eq!(
        buf.dirty[&inode_block][..inode_offset],
        live_block[..inode_offset]
    );
    assert_eq!(
        buf.dirty[&inode_block][inode_end..],
        live_block[inode_end..]
    );
    // Check the feature gate on a device that advertises write support.
    dev.writable.store(true, Ordering::SeqCst);
    let casefold_refusal = |err| matches!(err, Error::UnsupportedIncompat(bits) if bits == features::Incompat::CASEFOLD.bits());
    assert!(casefold_refusal(
        fs.apply_pwrite("/fold_small/copy-probe.bin", 0, &payload)
            .unwrap_err()
    ));
    assert!(casefold_refusal(
        fs.apply_pwrite_ino(InodeRef::new(ino, generation), 0, &payload)
            .unwrap_err()
    ));
    assert!(casefold_refusal(
        fs.apply_truncate_ino(InodeRef::new(ino, generation), 5123)
            .unwrap_err()
    ));
    dev.writable.store(false, Ordering::SeqCst);
    assert_eq!(fs.read_inode_verified(ino).unwrap().0.size, 0);
    let live = fs.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    assert_eq!(
        (live.inode, live.name.as_slice()),
        (ino, b"Copy-Probe.bin".as_slice())
    );
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
    println!("inode={ino} bytes={size} sectors=8 physical={physical} staged_blocks={expected:?} writes=0 flushes=0");

    if let Some(output) = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT") {
        use std::io::Write;
        let output = std::path::Path::new(&output);
        let mut image = std::fs::File::create_new(output.join("driver-grown.img")).unwrap();
        image.write_all(&grown).unwrap();
        image.sync_all().unwrap();
        checkpoint_strict_content(&fs, &original, buf, output, ContentCheckpoint::FirstBlock);
    }
    drop(fs);
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
}

#[test]
fn strict_casefold_grown_content_checkpoint() {
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the verified sparse-grown image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(fixture).unwrap();
    let dev = strict_content_device(&original, false);
    let fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(fs.sb.is_clean() && fs.csum.enabled);
    assert_eq!((fs.sb.block_size(), fs.sb.desc_size), (4096, 64));
    assert_eq!(fs.sb.block_group_count(), 1);
    let parent = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let alias = fs.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    let ino = alias.inode;
    assert_eq!(alias.name, b"Copy-Probe.bin");
    assert_eq!(fs.lookup_entry_at(parent, &alias.name).unwrap().inode, ino);

    let (inode, raw) = fs.read_inode_verified(ino).unwrap();
    assert!(inode.is_file() && inode.has_extents());
    assert_eq!((inode.size, inode.blocks, inode.links_count), (5123, 0, 1));
    assert_eq!(fs.map_inode_logical(&inode, 0).unwrap(), None);
    assert_eq!(fs.map_inode_logical(&inode, 1).unwrap(), None);
    let generation = inode.generation;
    let payload: Vec<_> = (0..5123).map(|i| ((i * 29 + 7) % 256) as u8).collect();
    dev.writable.store(true, Ordering::SeqCst);
    assert!(matches!(
        fs.apply_pwrite_ino(InodeRef::new(ino, generation), 0, &payload),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));

    dev.writable.store(false, Ordering::SeqCst);
    let (buf, size) = fs
        .stage_pwrite_chunk(ino, inode, raw, 0, 5123, &payload)
        .unwrap();
    let (staged, _) = fs.buffered_inode_verified(&buf, ino).unwrap();
    assert_eq!(
        (size, staged.size, staged.blocks, staged.links_count),
        (5123, 5123, 16, 1)
    );
    assert_eq!(staged.generation, generation);
    let first = fs.map_inode_logical(&staged, 0).unwrap().unwrap();
    let second = fs.map_inode_logical(&staged, 1).unwrap().unwrap();
    assert_ne!(first, second);
    assert_eq!(buf.dirty[&first], payload[..4096]);
    assert_eq!(buf.dirty[&second][..1027], payload[4096..]);
    assert!(buf.dirty[&second][1027..].iter().all(|&byte| byte == 0));

    let staged_sb = Superblock::parse(buf.dirty[&0][1024..2048].to_vec()).unwrap();
    assert!(fs.csum.verify_superblock(&staged_sb.raw));
    assert_eq!(staged_sb.free_blocks_count + 2, fs.sb.free_blocks_count);
    assert_eq!(staged_sb.free_inodes_count, fs.sb.free_inodes_count);
    let (table, offset) = fs.sb.descriptor_location(0);
    let descriptor = &buf.dirty[&table][offset..offset + 64];
    assert!(fs.csum.verify_bgd(0, descriptor, 64));
    let group = BlockGroupDescriptor::parse(descriptor, 64).unwrap();
    let live_group = &fs.groups[0];
    assert_eq!(group.free_blocks_count + 2, live_group.free_blocks_count);
    assert_eq!(group.free_inodes_count, live_group.free_inodes_count);
    assert_eq!(group.block_bitmap, live_group.block_bitmap);
    let mut bitmap = fs.read_block(group.block_bitmap).unwrap();
    for physical in [first, second] {
        assert!(physical < fs.sb.blocks_count);
        let bit = (physical - u64::from(fs.sb.first_data_block)) as u32;
        assert!(!crate::alloc::bit_is_set(&bitmap, bit));
        bitmap[bit as usize / 8] |= 1 << (bit % 8);
    }
    assert_eq!(buf.dirty[&group.block_bitmap], bitmap);
    let coverage = (fs.sb.blocks_per_group as usize).div_ceil(8);
    assert_eq!(
        crate::checksum::linux_crc32c(fs.csum.seed, &bitmap[..coverage]),
        group.block_bitmap_csum
    );
    let (inode_block, _) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
    let mut expected = [0, table, group.block_bitmap, inode_block, first, second];
    expected.sort_unstable();
    assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), expected);
    checkpoint_strict_content(
        &fs,
        &original,
        buf,
        std::path::Path::new(&output),
        ContentCheckpoint::FullPayload,
    );
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
    println!("inode={ino} bytes={size} tail=1027 sectors=16 staged_blocks={expected:?} source writes=0 flushes=0");
}

const STRICT_COPY_MTIME: (i64, u32) = (1_700_000_123, 456_789_100);

fn strict_copy_mtime_plan(fs: &Filesystem, handle: InodeRef, raw: &[u8]) -> Vec<u8> {
    let (seconds, nanos) = STRICT_COPY_MTIME;
    let updated = fs
        .plan_utimens(handle, [(0, crate::fs::UTIME_OMIT), (seconds, nanos)])
        .unwrap()
        .unwrap();
    assert_ne!(raw[0x10..0x14], updated[0x10..0x14]);
    assert_eq!(&updated[0x10..0x14], &(seconds as i32).to_le_bytes());
    assert_eq!(&updated[0x88..0x8c], &(nanos << 2).to_le_bytes());
    // Permit changes only to mtime, ctime, and the inode checksum.
    for (offset, (old, new)) in raw.iter().zip(&updated).enumerate() {
        if !matches!(offset, 0x0c..=0x13 | 0x7c..=0x7d | 0x82..=0x8b) {
            assert_eq!(old, new, "unexpected inode byte change at {offset:#x}");
        }
    }
    updated
}

#[test]
fn strict_casefold_content_mtime_checkpoint() {
    let (seconds, nanos) = STRICT_COPY_MTIME;
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the verified full-content image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(fixture).unwrap();
    let dev = strict_content_device(&original, false);
    let fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(fs.sb.is_clean() && fs.csum.enabled);
    assert_eq!((fs.sb.block_size(), fs.sb.inode_size), (4096, 256));
    let parent = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let alias = fs.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    let ino = alias.inode;
    assert_eq!(alias.name, b"Copy-Probe.bin");
    assert_eq!(fs.lookup_entry_at(parent, &alias.name).unwrap().inode, ino);
    let (inode, raw) = fs.read_inode_verified(ino).unwrap();
    assert_eq!((inode.size, inode.blocks, inode.links_count), (5123, 16, 1));
    let handle = InodeRef::new(ino, inode.generation);
    let omit = crate::fs::UTIME_OMIT;
    dev.writable.store(true, Ordering::SeqCst);
    assert!(matches!(
        fs.apply_utimens_ino(handle, 0, omit, seconds, nanos),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));
    dev.writable.store(false, Ordering::SeqCst);

    let updated = strict_copy_mtime_plan(&fs, handle, &raw);
    let mut buf = BlockBuffer::new(fs.sb.block_size());
    fs.buffer_write_inode(&mut buf, ino, &updated).unwrap();
    let (inode_block, offset) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
    assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), [inode_block]);
    let mut expected = fs.read_block(inode_block).unwrap();
    let offset = offset as usize;
    expected[offset..offset + raw.len()].copy_from_slice(&updated);
    assert_eq!(buf.dirty[&inode_block], expected);
    let (_, verified) = fs.buffered_inode_verified(&buf, ino).unwrap();
    assert_eq!(verified, updated);
    checkpoint_strict_content(
        &fs,
        &original,
        buf,
        std::path::Path::new(&output),
        ContentCheckpoint::ModificationTime,
    );
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
    println!("inode={ino} mtime={seconds}.{nanos:09} only inode-table block {inode_block} source writes=0 flushes=0");
}

#[test]
fn strict_casefold_create_then_grow_checked() {
    strict_copy_checked_mount_step(StrictCopyStep::Resize);
}

#[test]
fn strict_casefold_create_grow_write_checked() {
    strict_copy_checked_mount_step(StrictCopyStep::Write);
}

#[test]
fn strict_casefold_create_grow_write_mtime_checked() {
    strict_copy_checked_mount_step(StrictCopyStep::ModificationTime);
}

#[test]
fn strict_casefold_copy_flush_and_release_checked() {
    strict_copy_checked_mount_step(StrictCopyStep::FlushAndRelease { fail_flush: false });
    strict_copy_checked_mount_step(StrictCopyStep::FlushAndRelease { fail_flush: true });
}

fn strict_copy_next_guard<'a>(
    fs: &'a Filesystem,
    context: MountOperation<'a>,
) -> MountOperation<'a> {
    drop(context);
    fs.chmod_operation().unwrap()
}

fn strict_copy_stage_write(
    fs: &Filesystem,
    context: &MountOperation<'_>,
    handle: InodeRef,
    payload: &[u8],
) -> Result<(BlockBuffer, u64)> {
    fs.check_chmod_context(context)?;
    let (inode, raw) = fs.live_inode(handle)?;
    fs.stage_pwrite_chunk(handle.ino, inode, raw, 0, payload.len() as u64, payload)
}

#[test]
fn strict_casefold_copy_separate_callback_guards() {
    use crate::jbd2::read_checked_recovery_superblock;
    use crate::journal_writer::JournalWriter;
    use std::io::Write;

    const NAME: &[u8] = b"Copy-Probe.bin";
    const ALIAS: &[u8] = b"copy-probe.bin";
    const SIZE: u64 = 5123;
    let payload: Vec<_> = (0..SIZE).map(|i| ((i * 29 + 7) % 256) as u8).collect();
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let output = std::path::Path::new(&output);
    let original = std::fs::read(&fixture).unwrap();
    let dev = strict_content_device(&original, false);
    let mut fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(fs.sb.is_clean() && fs.csum.enabled);
    assert_eq!(
        (
            fs.sb.block_size(),
            fs.sb.desc_size,
            fs.sb.block_group_count()
        ),
        (4096, 64, 1)
    );
    assert_eq!(
        fs.sb.casefold_encoding().unwrap(),
        Some(crate::superblock::CasefoldEncoding::Utf8_12_1 { strict: true })
    );
    let before = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert!(before.is_clean() && before.uses_csum_v3() && before.uses_64bit());
    assert_eq!(fs.sb.last_orphan, 0);
    let parent = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let parent_inode = fs.read_inode_verified(parent).unwrap().0;
    let parent_ref = InodeRef::new(parent, parent_inode.generation);
    assert!(fs
        .linear_create_data_block(&parent_inode)
        .unwrap()
        .is_some());
    assert!(matches!(
        fs.lookup_entry_at(parent, ALIAS),
        Err(Error::NotFound)
    ));
    dev.writable.store(true, Ordering::SeqCst);
    let casefold_refusal = |error| matches!(error, Error::UnsupportedIncompat(bits) if bits == features::Incompat::CASEFOLD.bits());
    assert!(casefold_refusal(
        fs.apply_create_at(parent_ref, NAME, 0o644).unwrap_err()
    ));
    assert_eq!(dev.counts()[1..3], [0, 0]);

    // Set up the live journal on the fixture copy. Production admission stays gated.
    fs.managed_recovery = true;
    fs.mark_not_clean_once().unwrap();
    fs.set_recovery_marker(true).unwrap();
    fs.journal = Some(Mutex::new(
        JournalWriter::open(&fs)
            .unwrap()
            .unwrap()
            .holding_needs_recovery(),
    ));

    let atime_before;
    let child_ref = {
        let mut context = fs.chmod_operation().unwrap();
        let before_create = context.operation.stamp().unwrap();
        let plan = fs.plan_create_at(parent_ref, NAME, 0o644).unwrap();
        assert!(plan.linear_entry.is_some());
        let planned = fs.buffered_inode_verified(&plan.buf, plan.ino).unwrap().0;
        let child = InodeRef::new(plan.ino, planned.generation);
        assert_eq!(fs.commit_create_in(&mut context, plan).unwrap(), child.ino);
        assert!(matches!(
            context.operation.check(before_create),
            Err(Error::Stale)
        ));
        let (inode, _) = fs.live_inode(child).unwrap();
        assert!(inode.is_file() && inode.has_extents() && !inode.has_inline_data());
        assert_eq!((inode.size, inode.blocks, inode.links_count), (0, 0, 1));
        assert!(matches!(
            fs.try_enter_operation(),
            Err(Error::Unsupported("filesystem operation already active"))
        ));
        let after_create = dev.counts();
        assert!(matches!(
            fs.plan_create_at(parent_ref, ALIAS, 0o644),
            Err(Error::AlreadyExists)
        ));
        assert_eq!(dev.counts()[1..3], after_create[1..3]);

        context = strict_copy_next_guard(&fs, context);
        let before_resize = context.operation.stamp().unwrap();
        let (inode, raw) = fs.live_inode(child).unwrap();
        let resized = fs
            .build_sparse_grow_inode(child.ino, &inode, raw, SIZE)
            .unwrap();
        fs.check_chmod_context(&context).unwrap();
        fs.commit_metadata_in(&mut context, child.ino, &resized)
            .unwrap();
        assert!(matches!(
            context.operation.check(before_resize),
            Err(Error::Stale)
        ));
        assert_eq!(dev.counts()[1] - after_create[1], 7);
        assert_eq!(dev.counts()[2] - after_create[2], 4);
        let (after, _) = fs.live_inode(child).unwrap();
        assert_eq!((after.size, after.blocks, after.links_count), (SIZE, 0, 1));
        assert_eq!(after.block, inode.block);
        {
            context = strict_copy_next_guard(&fs, context);
            {
                let stamp = context.operation.stamp().unwrap();
                let counts = dev.counts();
                let image = dev.bytes();
                let stale = InodeRef::new(child.ino, after.generation.wrapping_add(1));
                assert!(matches!(
                    strict_copy_stage_write(&fs, &context, stale, &payload),
                    Err(Error::Stale)
                ));
                context.operation.check(stamp).unwrap();
                assert_eq!(dev.counts()[1..3], counts[1..3]);
                assert!(dev.bytes() == image);
                println!("stale write handle for inode {} refused before commit with zero writes and flushes", child.ino);
                context = strict_copy_next_guard(&fs, context);
            }
            let before_write = context.operation.stamp().unwrap();
            let counts = dev.counts();
            let sb = Superblock::read(dev.as_ref()).unwrap();
            let (buf, size) = strict_copy_stage_write(&fs, &context, child, &payload).unwrap();
            assert_eq!(size, SIZE);
            assert_eq!(dev.counts()[1..3], counts[1..3]);
            fs.check_chmod_context(&context).unwrap();
            context.effect(|| fs.commit_block_buffer(buf)).unwrap();
            assert!(matches!(
                context.operation.check(before_write),
                Err(Error::Stale)
            ));
            assert_eq!(dev.counts()[2] - counts[2], 4);

            let (written, _) = fs.live_inode(child).unwrap();
            assert_eq!(
                (written.size, written.blocks, written.links_count),
                (SIZE, 16, 1)
            );
            let first = fs.map_inode_logical(&written, 0).unwrap().unwrap();
            let second = fs.map_inode_logical(&written, 1).unwrap().unwrap();
            assert_ne!(first, second);
            assert_eq!(fs.read_block(first).unwrap(), payload[..4096]);
            let tail = fs.read_block(second).unwrap();
            assert_eq!(tail[..1027], payload[4096..]);
            assert!(tail[1027..].iter().all(|&byte| byte == 0));
            let updated = Superblock::read(dev.as_ref()).unwrap();
            assert_eq!(updated.free_blocks_count + 2, sb.free_blocks_count);
            assert_eq!(updated.free_inodes_count, sb.free_inodes_count);

            context = strict_copy_next_guard(&fs, context);
            let before_mtime = context.operation.stamp().unwrap();
            let counts = dev.counts();
            let (written, raw_written) = fs.live_inode(child).unwrap();
            let attr = strict_copy_mtime_plan(&fs, child, &raw_written);
            assert_eq!(dev.counts()[1..3], counts[1..3]);
            fs.check_chmod_context(&context).unwrap();
            fs.commit_metadata_in(&mut context, child.ino, &attr)
                .unwrap();
            assert!(matches!(
                context.operation.check(before_mtime),
                Err(Error::Stale)
            ));
            assert_eq!(dev.counts()[1] - counts[1], 7);
            assert_eq!(dev.counts()[2] - counts[2], 4);
            assert_eq!(fs.live_inode(child).unwrap().1, attr);

            atime_before = (written.atime, written.atime_nsec);
        }
        for name in [ALIAS, NAME] {
            let entry = fs.lookup_entry_at(parent, name).unwrap();
            assert_eq!((entry.inode, entry.name.as_slice()), (child.ino, NAME));
        }
        child
    };
    assert!(casefold_refusal(
        fs.apply_truncate_ino(child_ref, SIZE + 1).unwrap_err()
    ));
    let counts = dev.counts();
    assert!(casefold_refusal(
        fs.apply_pwrite_ino(child_ref, 0, &payload).unwrap_err()
    ));
    assert_eq!(dev.counts()[1..3], counts[1..3]);
    let counts = dev.counts();
    let (seconds, nanos) = STRICT_COPY_MTIME;
    assert!(casefold_refusal(
        fs.apply_utimens_ino(child_ref, 0, crate::fs::UTIME_OMIT, seconds, nanos)
            .unwrap_err()
    ));
    assert_eq!(dev.counts()[1..3], counts[1..3]);
    let name = "driver-copy-callbacks";
    let live_journal = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert_eq!(
        (live_journal.sequence, live_journal.start),
        (before.sequence.wrapping_add(4), 0)
    );
    assert_ne!(
        Superblock::read(dev.as_ref()).unwrap().feature_incompat
            & features::Incompat::RECOVER.bits(),
        0
    );
    strict_copy_flush_and_finish(fs, &dev, live_journal.sequence, false);

    dev.writable.store(false, Ordering::SeqCst);
    let reopened = Filesystem::mount_lazy(dev.clone()).unwrap();
    let journal = read_checked_recovery_superblock(&reopened)
        .unwrap()
        .unwrap();
    assert!(journal.is_clean());
    assert!(reopened.sb.is_clean());
    assert_eq!(
        reopened.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    assert_eq!(journal.sequence, live_journal.sequence);
    let (child, _) = reopened.live_inode(child_ref).unwrap();
    assert_eq!((child.size, child.blocks), (SIZE, 16));
    let (seconds, nanos) = atime_before;
    assert_eq!((child.mtime, child.mtime_nsec), STRICT_COPY_MTIME);
    assert_eq!((child.atime, child.atime_nsec), (seconds, nanos));
    let atime_ns = seconds * 1_000_000_000 + i64::from(nanos);
    std::fs::write(
        output.join(format!("{name}-before.json")),
        format!("{{\"atime_ns\":{atime_ns}}}\n"),
    )
    .unwrap();
    let mut file = std::fs::File::create_new(output.join(format!("{name}.img"))).unwrap();
    file.write_all(&dev.bytes()).unwrap();
    file.sync_all().unwrap();
    assert!(std::fs::read(fixture).unwrap() == original);
    println!("separate callback guards completed inode={} generation={} size={SIZE} sectors=16 journal sequence {} -> {} cursor {}", child_ref.ino, child.generation, before.sequence, journal.sequence, journal.start);
}

fn strict_copy_flush_and_finish(fs: Filesystem, dev: &Device, sequence: u32, failed_flush: bool) {
    use crate::jbd2::read_checked_recovery_superblock;

    let counts = dev.counts();
    let bytes = dev.bytes();
    if failed_flush {
        dev.fail_flush.store(counts[2] + 1, Ordering::SeqCst);
    }
    let mut context = fs.chmod_operation().unwrap();
    let flush = context.effect(|| fs.flush());
    if failed_flush {
        assert!(
            matches!(flush, Err(Error::Io(error)) if error.to_string() == "injected flush failure")
        );
        assert_eq!(context.operation.status().health, Health::Faulted);
        assert!(fs.operation_failed.load(Ordering::SeqCst));
    } else {
        flush.unwrap();
        assert_eq!(context.operation.status().health, Health::Healthy);
    }
    assert_eq!(dev.counts()[1..3], [counts[1], counts[2] + 1]);
    assert!(dev.bytes() == bytes);
    let after_flush = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert_eq!((after_flush.sequence, after_flush.start), (sequence, 0));
    assert_ne!(
        Superblock::read(dev).unwrap().feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    drop(context);

    let counts = dev.counts();
    let release = fs.finish();
    if failed_flush {
        assert!(matches!(
            release,
            Err(Error::Corrupt(
                "private operation failed; reopen for recovery"
            ))
        ));
        assert_eq!(dev.counts()[1..3], counts[1..3]);
        assert!(dev.bytes() == bytes);
    } else {
        release.unwrap();
        assert_eq!(dev.counts()[1..3], [counts[1] + 2, counts[2] + 3]);
    }
}

fn plan_strict_content_grow(
    fs: &Filesystem,
    original: &[u8],
    ino: u32,
    inode: &Inode,
    raw: Vec<u8>,
) -> Vec<u8> {
    const SIZE: usize = 5123;
    let updated = fs
        .build_sparse_grow_inode(ino, inode, raw, SIZE as u64)
        .unwrap();
    let mut plan = BlockBuffer::new(fs.sb.block_size());
    fs.buffer_write_inode(&mut plan, ino, &updated).unwrap();
    let (block, offset) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
    assert_eq!(plan.dirty.len(), 1);
    let staged = &plan.dirty[&block];
    let live = fs.read_block(block).unwrap();
    let offset = offset as usize;
    let end = offset + usize::from(fs.sb.inode_size);
    assert!(staged[..offset] == live[..offset] && staged[end..] == live[end..]);
    let (child, _) = fs.buffered_inode_verified(&plan, ino).unwrap();
    assert_eq!(
        (child.size, child.blocks, child.links_count),
        (SIZE as u64, 0, 1)
    );
    assert_eq!(child.generation, inode.generation);
    assert_eq!(child.block, inode.block);

    let mut grown = original.to_vec();
    let start = block as usize * 4096;
    grown[start..start + 4096].copy_from_slice(staged);
    let view = Filesystem::mount_lazy(strict_content_device(&grown, false)).unwrap();
    let inode_ref = InodeRef::new(ino, inode.generation);
    let mut bytes = vec![0xff; SIZE + 1];
    assert_eq!(view.read_ino(inode_ref, 0, &mut bytes).unwrap(), SIZE);
    assert!(bytes[..SIZE].iter().all(|&byte| byte == 0));
    assert_eq!(bytes[SIZE], 0xff);
    assert_eq!(view.map_inode_logical(&child, 0).unwrap(), None);
    assert_eq!(view.map_inode_logical(&child, 1).unwrap(), None);
    let parent = view.lookup_path_bytes(b"/fold_small").unwrap();
    let alias = view.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    assert_eq!(
        (alias.inode, alias.name.as_slice()),
        (ino, b"Copy-Probe.bin".as_slice())
    );
    println!(
        "Sparse grow plan: inode {ino}, size {SIZE}, sectors 0, only inode-table block {block}"
    );
    grown
}

#[test]
fn strict_copy_admission_requires_a_checked_view() {
    use crate::inode_roles::Role;
    use crate::jbd2::read_checked_recovery_superblock;
    use crate::ownership;

    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let original = std::fs::read(fixture).unwrap();
    let dev = strict_content_device(&original, false);
    let fs = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert_eq!(
        (
            fs.sb.block_size(),
            fs.sb.block_group_count(),
            fs.sb.desc_size
        ),
        (4096, 1, 64)
    );
    assert_eq!(
        fs.sb.casefold_encoding().unwrap(),
        Some(crate::superblock::CasefoldEncoding::Utf8_12_1 { strict: true })
    );
    assert!(fs.sb.is_clean() && fs.csum.enabled);
    assert_eq!(fs.sb.last_orphan, 0);
    let parent = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let (dir, _) = fs.read_inode_verified(parent).unwrap();
    assert!(fs.linear_create_data_block(&dir).unwrap().is_some());
    assert!(matches!(
        fs.lookup_entry_at(parent, b"Copy-Probe.bin"),
        Err(Error::NotFound)
    ));
    let journal = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert!(journal.is_clean() && journal.uses_64bit() && journal.uses_csum_v3());

    let empty = BlockBuffer::new(4096);
    let limits = crate::fs::STRICT_COPY_OWNERSHIP_LIMITS;
    let owners = ownership::build(&fs, &empty, limits).unwrap();
    assert!(owners.inodes.iter().any(|record| record.ino == parent
        && record.generation == dir.generation
        && record.role == Role::Directory));
    assert!(owners
        .inodes
        .iter()
        .any(|record| record.ino == fs.sb.journal_inode && record.role == Role::Journal));
    assert_eq!(
        owners.inodes.len() as u32,
        fs.sb.inodes_count - fs.sb.free_inodes_count
    );
    let blocks: u64 = owners
        .claims
        .iter()
        .map(|claim| claim.end - claim.start)
        .sum();
    assert_eq!(blocks, fs.sb.blocks_count - fs.sb.free_blocks_count);

    // Advertising writability and taking a guard do not create a checked view.
    dev.writable.store(true, Ordering::SeqCst);
    let held = fs.try_enter_operation().unwrap();
    let stamp = held.stamp().unwrap();
    assert!(matches!(
        ownership::build_in_operation(&fs, &empty, limits, &held),
        Err(Error::Unsupported(
            "ownership requires a checked post-replay view"
        ))
    ));
    held.check(stamp).unwrap();
    drop(held);
    let casefold = features::Incompat::CASEFOLD.bits();
    assert!(
        matches!(fs.apply_create_at(parent, b"Copy-Probe.bin", 0o644), Err(Error::UnsupportedIncompat(bits)) if bits == casefold)
    );
    assert!(
        matches!(Filesystem::mount_recovering(dev.clone()), Err(Error::UnsupportedIncompat(bits)) if bits == casefold)
    );
    drop(fs);
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
    println!("Strict clean preflight: {} allocated inodes, {} ownership ranges, {blocks} owned blocks, {} charged reads, journal cursor {}; checked view and public write routes refused with zero writes and flushes", owners.inodes.len(), owners.claims.len(), owners.charged_reads, journal.start);
}

#[test]
fn strict_copy_checked_mount_releases_the_clean_fixture() {
    use crate::jbd2::read_checked_recovery_superblock;

    const PARENT: &[u8] = b"/fold_small";
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let original = std::fs::read(fixture).unwrap();
    let dev = strict_content_device(&original, true);
    let recover = features::Incompat::RECOVER.bits();
    let fs = Filesystem::mount_strict_copy_checked(dev.clone(), PARENT).unwrap();
    assert_eq!(dev.counts()[1..3], [2, 2]);
    assert!(!fs.sb.is_clean());
    assert_ne!(fs.sb.feature_incompat & recover, 0);
    fs.checked_ownership(None).unwrap();
    let journal = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert_eq!(journal.start, 0);
    let parent = fs.lookup_path_bytes(PARENT).unwrap();
    assert!(
        matches!(fs.apply_create_at(parent, b"Copy-Probe.bin", 0o644), Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits())
    );
    assert_eq!(dev.counts()[1..3], [2, 2]);
    fs.finish().unwrap();
    assert_eq!(dev.counts()[1..3], [4, 5]);
    assert!(dev.bytes() == original);

    // A recovery-marked input goes to recovery qualification, not this clean entry.
    let mut pending = original.clone();
    crate::journal_apply::set_needs_recovery_in(&mut pending[1024..2048], true);
    let dev = strict_content_device(&pending, true);
    assert!(matches!(
        Filesystem::mount_strict_copy_checked(dev.clone(), PARENT),
        Err(Error::Unsupported(
            "strict copy requires a clean casefold profile"
        ))
    ));
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == pending);

    let mut miscounted = original.clone();
    let sb = &mut miscounted[1024..2048];
    let blocks = u32::from_le_bytes(sb[12..16].try_into().unwrap());
    sb[12..16].copy_from_slice(&(blocks + 1).to_le_bytes());
    let checksum = crate::checksum::linux_crc32c(!0, &sb[..1020]);
    sb[1020..1024].copy_from_slice(&checksum.to_le_bytes());
    let dev = strict_content_device(&miscounted, true);
    assert!(matches!(
        Filesystem::mount_strict_copy_checked(dev.clone(), PARENT),
        Err(Error::Corrupt("strict copy allocation counts"))
    ));
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == miscounted);

    let dev = strict_content_device(&original, true);
    assert!(matches!(
        Filesystem::mount_strict_copy_checked(dev.clone(), b"/"),
        Err(Error::Unsupported(
            "strict copy requires a small linear casefold parent"
        ))
    ));
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);

    let dev = strict_content_device(&original, true);
    dev.fail_flush.store(2, Ordering::SeqCst);
    assert!(
        matches!(Filesystem::mount_strict_copy_checked(dev.clone(), PARENT), Err(Error::Io(error)) if error.to_string() == "injected flush failure")
    );
    assert_eq!(dev.counts()[1..3], [2, 2]);
    let failed = Superblock::read(dev.as_ref()).unwrap();
    assert!(!failed.is_clean());
    assert_ne!(failed.feature_incompat & recover, 0);

    println!("Private strict checked mount verified and released byte-identically; unsupported profiles refused with zero writes and flushes; failed marker flush kept recovery set");
}

#[test]
fn strict_copy_checked_mount_creates_one_empty_file() {
    strict_copy_checked_mount_step(StrictCopyStep::Create);
}

enum StrictCopyStep {
    Create,
    Resize,
    Write,
    ModificationTime,
    FlushAndRelease { fail_flush: bool },
}

fn strict_copy_checked_mount_step(step: StrictCopyStep) {
    use crate::extent::ownership::Role as ExtentRole;
    use crate::fs::STRICT_COPY_OWNERSHIP_LIMITS;
    use crate::inode_roles::Role;
    use crate::jbd2::read_checked_recovery_superblock;
    use crate::ownership::{build_in_operation, InodeOwner, Owner};
    use std::io::Write;

    const PARENT: &[u8] = b"/fold_small";
    const NAME: &[u8] = b"Copy-Probe.bin";
    const ALIAS: &[u8] = b"copy-probe.bin";
    const GROWN_SIZE: u64 = 5123;
    let (transactions, output_name) = match step {
        StrictCopyStep::Create => (1, "driver-checked-create"),
        StrictCopyStep::Resize => (2, "driver-create-grown"),
        StrictCopyStep::Write => (3, "driver-copy-content"),
        StrictCopyStep::ModificationTime => (4, "driver-copy-timestamp"),
        StrictCopyStep::FlushAndRelease { fail_flush: false } => (4, "driver-copy-flushed"),
        StrictCopyStep::FlushAndRelease { fail_flush: true } => (4, "driver-copy-flush-failed"),
    };
    let update_mtime = matches!(
        step,
        StrictCopyStep::ModificationTime | StrictCopyStep::FlushAndRelease { .. }
    );
    let write_content = matches!(step, StrictCopyStep::Write) || update_mtime;
    let (expected, sectors) = match step {
        StrictCopyStep::Create => (Vec::new(), 0),
        StrictCopyStep::Resize => (vec![0; GROWN_SIZE as usize], 0),
        _ => (
            (0..GROWN_SIZE)
                .map(|i| ((i * 29 + 7) % 256) as u8)
                .collect(),
            16,
        ),
    };

    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(&fixture).unwrap();
    let dev = strict_content_device(&original, true);
    let fs = Filesystem::mount_strict_copy_checked(dev.clone(), PARENT).unwrap();
    let journal_before = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    let before = dev.counts();
    assert!(matches!(
        fs.apply_create("/fold_small/Copy-Probe.bin", 0o644),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));

    let mut context = fs.chmod_operation().unwrap();
    let stamp = context.operation.stamp().unwrap();
    let parent = fs.lookup_path_bytes(PARENT).unwrap();
    let (dir, _) = fs.read_inode_verified(parent).unwrap();
    let parent_ref = InodeRef::new(parent, dir.generation);
    assert!(fs.linear_create_data_block(&dir).unwrap().is_some());
    let current = build_in_operation(
        &fs,
        &BlockBuffer::new(fs.sb.block_size()),
        STRICT_COPY_OWNERSHIP_LIMITS,
        &context.operation,
    )
    .unwrap();
    let plan = fs.plan_create_at(parent_ref, NAME, 0o644).unwrap();
    assert!(plan.linear_entry.is_some());
    let mut staged = build_in_operation(
        &fs,
        &plan.buf,
        STRICT_COPY_OWNERSHIP_LIMITS,
        &context.operation,
    )
    .unwrap();
    let create_reads = staged.charged_reads;
    let ino = plan.ino;
    let index = staged
        .inodes
        .binary_search_by_key(&ino, |owner| owner.ino)
        .unwrap();
    let child = staged.inodes.remove(index);
    assert_eq!(
        (child.role, child.size, child.sectors, child.links),
        (Role::Regular, 0, 0, 1)
    );
    assert_eq!(staged.inodes, current.inodes);
    assert_eq!(staged.claims, current.claims);
    assert_eq!(staged.tree_records, current.tree_records);
    context.operation.check(stamp).unwrap();
    assert_eq!(dev.counts()[1..3], before[1..3]);

    assert_eq!(fs.commit_create_in(&mut context, plan).unwrap(), ino);
    assert!(matches!(context.operation.check(stamp), Err(Error::Stale)));
    let child_ref = InodeRef::new(ino, child.generation);
    let (inode, raw) = fs.live_inode(child_ref).unwrap();
    assert!(inode.is_file() && inode.has_extents());
    assert_eq!((inode.size, inode.blocks, inode.links_count), (0, 0, 1));
    for name in [ALIAS, NAME] {
        let entry = fs.lookup_entry_at(parent, name).unwrap();
        assert_eq!((entry.inode, entry.name.as_slice()), (ino, NAME));
    }
    let after = dev.counts();
    assert!(matches!(
        fs.plan_create_at(parent_ref, ALIAS, 0o644),
        Err(Error::AlreadyExists)
    ));
    assert_eq!(dev.counts()[1..3], after[1..3]);

    if !matches!(step, StrictCopyStep::Create) {
        let stamp = context.operation.stamp().unwrap();
        let resized = fs
            .build_sparse_grow_inode(ino, &inode, raw, GROWN_SIZE)
            .unwrap();
        let mut buf = BlockBuffer::new(fs.sb.block_size());
        fs.buffer_write_inode(&mut buf, ino, &resized).unwrap();
        let (table, _) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
        assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), [table]);

        let grown = build_in_operation(&fs, &buf, STRICT_COPY_OWNERSHIP_LIMITS, &context.operation)
            .unwrap();
        staged.inodes.insert(
            index,
            InodeOwner {
                size: GROWN_SIZE,
                ..child
            },
        );
        assert_eq!(grown.inodes, staged.inodes);
        assert_eq!(grown.claims, staged.claims);
        assert_eq!(grown.tree_records, staged.tree_records);
        context.operation.check(stamp).unwrap();
        assert_eq!(dev.counts()[1..3], after[1..3]);
        fs.check_chmod_context(&context).unwrap();
        fs.commit_guarded_buffer(&mut context, buf).unwrap();
        assert!(matches!(context.operation.check(stamp), Err(Error::Stale)));
        assert_eq!(dev.counts()[1..3], [after[1] + 7, after[2] + 4]);
        let (live, _) = fs.live_inode(child_ref).unwrap();
        assert_eq!(
            (live.size, live.blocks, live.links_count),
            (GROWN_SIZE, 0, 1)
        );
        assert_eq!(live.block, inode.block);
        assert_eq!(fs.lookup_entry_at(parent, ALIAS).unwrap().inode, ino);
        println!(
            "Private checked sparse resize: inode {ino} generation {}, size {GROWN_SIZE}, sectors 0, {} unchanged claims, {} staged charged reads",
            child.generation, grown.claims.len(), grown.charged_reads,
        );
    }

    if write_content {
        let stamp = context.operation.stamp().unwrap();
        let before = dev.counts();
        let sb_before = Superblock::read(dev.as_ref()).unwrap();
        let (buf, size) = strict_copy_stage_write(&fs, &context, child_ref, &expected).unwrap();
        assert_eq!(size, GROWN_SIZE);
        let (inode, _) = fs.buffered_inode_verified(&buf, ino).unwrap();
        let first = fs.map_inode_logical(&inode, 0).unwrap().unwrap();
        let second = fs.map_inode_logical(&inode, 1).unwrap().unwrap();
        assert_ne!(first, second);
        let block_size = fs.sb.block_size() as usize;
        let (prefix, tail) = expected.split_at(block_size);
        assert_eq!(buf.dirty[&first], prefix);
        assert_eq!(buf.dirty[&second][..tail.len()], *tail);
        assert!(buf.dirty[&second][tail.len()..]
            .iter()
            .all(|&byte| byte == 0));

        let written =
            build_in_operation(&fs, &buf, STRICT_COPY_OWNERSHIP_LIMITS, &context.operation)
                .unwrap();
        staged.inodes[index].sectors = sectors;
        assert_eq!(written.inodes, staged.inodes);
        // A contiguous allocation may be represented by one extent.
        let mut blocks = Vec::new();
        let existing_claims = written.claims.iter().filter(|claim| {
            let Owner::Inode {
                ino: owner,
                generation,
                role: Role::Regular,
                storage:
                    ExtentRole::Data {
                        logical,
                        unwritten: false,
                    },
            } = claim.owner
            else {
                return true;
            };
            if owner != ino {
                return true;
            }
            assert_eq!(generation, child.generation);
            assert!((1..=2).contains(&(claim.end - claim.start)));
            blocks.extend(
                (claim.start..claim.end)
                    .enumerate()
                    .map(|(offset, block)| (logical + offset as u64, block)),
            );
            false
        });
        assert!(
            existing_claims.eq(staged.claims.iter()),
            "write changed existing block claims"
        );
        blocks.sort_unstable();
        assert_eq!(blocks, [(0, first), (1, second)]);

        context.operation.check(stamp).unwrap();
        assert_eq!(dev.counts()[1..3], before[1..3]);
        fs.check_chmod_context(&context).unwrap();
        fs.commit_guarded_buffer(&mut context, buf).unwrap();
        assert!(matches!(context.operation.check(stamp), Err(Error::Stale)));
        assert_eq!(dev.counts()[2] - before[2], 4);
        let sb_after = Superblock::read(dev.as_ref()).unwrap();
        assert_eq!(sb_after.free_blocks_count + 2, sb_before.free_blocks_count);
        assert_eq!(sb_after.free_inodes_count, sb_before.free_inodes_count);
        let alias = fs.lookup_entry_at(parent, ALIAS).unwrap();
        assert_eq!((alias.inode, alias.name.as_slice()), (ino, NAME));
        println!(
            "Private checked content write: inode {ino} generation {}, size {size}, sectors {sectors}, two new data blocks, {} unchanged claims, {} staged charged reads",
            child.generation, staged.claims.len(), written.charged_reads,
        );
        staged = written;
    }

    let mut atime_before = None;
    if update_mtime {
        let stamp = context.operation.stamp().unwrap();
        let counts = dev.counts();
        let (inode, raw) = fs.live_inode(child_ref).unwrap();
        let atime = (inode.atime, inode.atime_nsec);
        let updated = strict_copy_mtime_plan(&fs, child_ref, &raw);
        let mut buf = BlockBuffer::new(fs.sb.block_size());
        fs.buffer_write_inode(&mut buf, ino, &updated).unwrap();
        let (table, _) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
        assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), [table]);
        let (inode, raw) = fs.buffered_inode_verified(&buf, ino).unwrap();
        assert_eq!(raw, updated);
        assert_eq!((inode.mtime, inode.mtime_nsec), STRICT_COPY_MTIME);
        assert_eq!((inode.atime, inode.atime_nsec), atime);
        let timestamped =
            build_in_operation(&fs, &buf, STRICT_COPY_OWNERSHIP_LIMITS, &context.operation)
                .unwrap();
        assert_eq!(timestamped.inodes, staged.inodes);
        assert_eq!(timestamped.claims, staged.claims);
        assert_eq!(timestamped.tree_records, staged.tree_records);
        context.operation.check(stamp).unwrap();
        assert_eq!(dev.counts()[1..3], counts[1..3]);
        fs.check_chmod_context(&context).unwrap();
        fs.commit_guarded_buffer(&mut context, buf).unwrap();
        assert!(matches!(context.operation.check(stamp), Err(Error::Stale)));
        assert_eq!(dev.counts()[1..3], [counts[1] + 7, counts[2] + 4]);
        assert_eq!(fs.live_inode(child_ref).unwrap().1, updated);
        atime_before = Some(atime);
        let (seconds, nanos) = STRICT_COPY_MTIME;
        println!(
            "Private checked modification time: inode {ino} generation {}, mtime {seconds}.{nanos:09}, atime preserved, {} unchanged claims, {} staged charged reads",
            child.generation, timestamped.claims.len(), timestamped.charged_reads,
        );
    }
    drop(context);

    let counts = dev.counts();
    assert!(matches!(
        fs.apply_truncate_ino(child_ref, GROWN_SIZE + 1),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));
    if write_content {
        assert!(matches!(
            fs.apply_pwrite_ino(child_ref, 0, &expected),
            Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
        ));
    }
    if update_mtime {
        let (seconds, nanos) = STRICT_COPY_MTIME;
        assert!(matches!(
            fs.apply_utimens_ino(child_ref, 0, crate::fs::UTIME_OMIT, seconds, nanos),
            Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
        ));
    }
    assert_eq!(dev.counts()[1..3], counts[1..3]);
    let journal_after = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    assert_eq!(journal_after.start, 0);
    assert_eq!(
        journal_after.sequence,
        journal_before.sequence.wrapping_add(transactions)
    );
    assert_ne!(
        fs.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let failed_flush = if let StrictCopyStep::FlushAndRelease { fail_flush } = step {
        strict_copy_flush_and_finish(fs, &dev, journal_after.sequence, fail_flush);
        fail_flush
    } else {
        fs.finish().unwrap();
        false
    };
    let released = Superblock::read(dev.as_ref()).unwrap();
    assert_eq!(released.is_clean(), !failed_flush);
    assert_eq!(
        released.feature_incompat & features::Incompat::RECOVER.bits() != 0,
        failed_flush
    );
    dev.writable.store(false, Ordering::SeqCst);
    let reopened = Filesystem::mount_lazy(dev.clone()).unwrap();
    let journal = read_checked_recovery_superblock(&reopened)
        .unwrap()
        .unwrap();
    assert_eq!(
        (journal.sequence, journal.start),
        (journal_after.sequence, 0)
    );
    let alias = reopened.lookup_entry_at(parent, ALIAS).unwrap();
    assert_eq!((alias.inode, alias.name.as_slice()), (ino, NAME));
    let (released_inode, _) = reopened.live_inode(child_ref).unwrap();
    let size = expected.len();
    assert_eq!(
        (released_inode.size, released_inode.blocks),
        (size as u64, sectors)
    );
    let mut bytes = vec![0xff; size + 1];
    assert_eq!(reopened.read_ino(child_ref, 0, &mut bytes).unwrap(), size);
    assert_eq!(bytes[..size], expected);
    assert_eq!(bytes[size], 0xff);
    assert_eq!(std::fs::read(fixture).unwrap(), original);
    let output = std::path::Path::new(&output);
    if let Some((seconds, nanos)) = atime_before {
        assert_eq!(
            (released_inode.mtime, released_inode.mtime_nsec),
            STRICT_COPY_MTIME
        );
        assert_eq!(
            (released_inode.atime, released_inode.atime_nsec),
            (seconds, nanos)
        );
        let atime_ns = seconds * 1_000_000_000 + i64::from(nanos);
        std::fs::write(
            output.join(format!("{output_name}-before.json")),
            format!("{{\"atime_ns\":{atime_ns}}}\n"),
        )
        .unwrap();
    }
    let mut file = std::fs::File::create_new(output.join(format!("{output_name}.img"))).unwrap();
    file.write_all(&dev.bytes()).unwrap();
    file.sync_all().unwrap();
    println!(
        "Private checked create: inode {ino}, {} unchanged claims, {} current and {} staged charged reads; duplicate refused with zero writes and flushes",
        current.claims.len(),
        current.charged_reads,
        create_reads,
    );
    match step {
        StrictCopyStep::FlushAndRelease { fail_flush: false } => {
            println!("Private checked flush and release: flush preserved journal state and clean finish passed");
        }
        StrictCopyStep::FlushAndRelease { fail_flush: true } => {
            println!("Private checked flush failure: finish refused, recovery marker retained, zero cleanup writes and flushes");
        }
        _ => {}
    }
}

fn strict_content_device(original: &[u8], writable: bool) -> Arc<Device> {
    Arc::new(Device {
        bytes: Mutex::new(original.to_vec()),
        calls: std::array::from_fn(|_| AtomicUsize::new(0)),
        fail_write: AtomicUsize::new(0),
        fail_flush: AtomicUsize::new(0),
        panic_flush: AtomicUsize::new(0),
        writable: AtomicBool::new(writable),
    })
}

#[derive(Clone, Copy)]
enum ContentCheckpoint {
    FirstBlock,
    FullPayload,
    ModificationTime,
}

fn checkpoint_strict_content(
    fs: &Filesystem,
    original: &[u8],
    buf: BlockBuffer,
    output: &std::path::Path,
    kind: ContentCheckpoint,
) {
    use crate::jbd2::{journal_block_to_physical, read_checked_recovery_superblock};
    use crate::journal_writer::JournalWriter;
    use std::io::Write;

    let before = read_checked_recovery_superblock(fs).unwrap().unwrap();
    assert!(before.is_clean() && before.uses_csum_v3() && before.uses_64bit());
    let journal_inode = fs.read_inode_verified(fs.sb.journal_inode).unwrap().0;
    let mut writer = JournalWriter::open(fs).unwrap().unwrap();
    let mut transaction = writer.begin();
    let mut staged = original.to_vec();
    for (block, bytes) in buf.dirty {
        let offset = block as usize * 4096;
        staged[offset..offset + 4096].copy_from_slice(&bytes);
        transaction.add_write(block, bytes).unwrap();
    }
    let logged = transaction.commit_for(&before).unwrap().len();
    let (expected_logged, expected_writes, staged_name, content_name, label) = match kind {
        ContentCheckpoint::FirstBlock => (
            7,
            16,
            "driver-staged.img",
            "driver-content.img",
            "Driver content",
        ),
        ContentCheckpoint::FullPayload => (
            8,
            18,
            "driver-full-staged.img",
            "driver-full-content.img",
            "Driver full content",
        ),
        ContentCheckpoint::ModificationTime => (
            3,
            8,
            "driver-timestamp-staged.img",
            "driver-timestamp.img",
            "Driver timestamp",
        ),
    };
    assert_eq!(logged, expected_logged);
    let journal_blocks: Vec<_> = (0..=logged as u64)
        .map(|logical| {
            journal_block_to_physical(fs, &journal_inode, logical)
                .unwrap()
                .unwrap()
        })
        .collect();
    assert!(transaction
        .writes
        .iter()
        .all(|write| !journal_blocks.contains(&write.fs_block)));
    let target = strict_content_device(original, true);
    writer.commit(target.as_ref(), &transaction).unwrap();
    assert!(writer.is_healthy());
    let [_, writes, flushes, _] = target.counts();
    assert_eq!((writes, flushes), (expected_writes, 4));

    target.writable.store(false, Ordering::SeqCst);
    let checked = Filesystem::mount_lazy(target.clone()).unwrap();
    assert!(checked.sb.is_clean() && fs.csum.verify_superblock(&checked.sb.raw));
    assert_eq!(
        checked.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let after = read_checked_recovery_superblock(&checked).unwrap().unwrap();
    assert_eq!(after.sequence, before.sequence.wrapping_add(1));
    assert!(after.is_clean() && after.uses_csum_v3() && after.uses_64bit());
    let journaled = target.bytes();
    let differences: Vec<_> = journaled
        .chunks_exact(4096)
        .zip(staged.chunks_exact(4096))
        .enumerate()
        .filter_map(|(i, (on_disk, planned))| (on_disk != planned).then_some(i as u64))
        .collect();
    assert!(differences.contains(&journal_blocks[0]));
    assert!(differences
        .iter()
        .all(|block| journal_blocks.contains(block)));

    let write_image = |name, image: &[u8]| {
        let mut file = std::fs::File::create_new(output.join(name)).unwrap();
        file.write_all(image).unwrap();
        file.sync_all().unwrap();
    };
    if matches!(kind, ContentCheckpoint::FirstBlock) {
        for (name, cut) in [
            ("driver-unpublished.img", ContentCut::BeforePublication),
            ("driver-published.img", ContentCut::AfterPublication),
        ] {
            let interrupted =
                interrupt_strict_content(fs, original, &transaction, &journal_blocks, cut);
            write_image(name, &interrupted);
        }
    }
    write_image(staged_name, &staged);
    write_image(content_name, &journaled);
    println!(
        "{label} checkpoint: {writes} writes, {flushes} flushes, sequence {} -> {}, cursor {}, journal differences {differences:?}",
        before.sequence, after.sequence, after.start
    );
}

enum ContentCut {
    BeforePublication,
    AfterPublication,
}

fn interrupt_strict_content(
    fs: &Filesystem,
    original: &[u8],
    transaction: &crate::transaction::Transaction,
    journal_blocks: &[u64],
    cut: ContentCut,
) -> Vec<u8> {
    use crate::jbd2::{journal_block_to_physical, read_checked_recovery_superblock};
    use crate::journal_writer::JournalWriter;

    const STOP: &str = "stop at the content journal boundary";

    struct StopAfterFlush<'a> {
        target: &'a Device,
        flushes: usize,
        next_offset: u64,
    }

    impl BlockDevice for StopAfterFlush<'_> {
        fn read_at(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
            self.target.read_at(offset, bytes)
        }

        fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
            if self.target.counts()[2] == self.flushes {
                assert_eq!((offset, bytes.len()), (self.next_offset, 4096));
                return Err(std::io::Error::other(STOP).into());
            }
            self.target.write_at(offset, bytes)
        }

        fn flush(&self) -> Result<()> {
            self.target.flush()
        }

        fn size_bytes(&self) -> u64 {
            self.target.size_bytes()
        }

        fn is_writable(&self) -> bool {
            true
        }
    }

    let (name, start, flush_limit, next_block) = match cut {
        ContentCut::BeforePublication => ("Unpublished", 0, 1, journal_blocks[0]),
        ContentCut::AfterPublication => ("Published", 1, 2, transaction.writes[0].fs_block),
    };
    let target = strict_content_device(original, true);
    let boundary = StopAfterFlush {
        target: target.as_ref(),
        flushes: flush_limit,
        next_offset: next_block * 4096,
    };
    let mut writer = JournalWriter::open(fs).unwrap().unwrap();
    let error = writer.commit(&boundary, transaction).unwrap_err();
    assert!(matches!(error, Error::Io(err) if err.to_string() == STOP));
    assert!(!writer.is_healthy());
    let [_, writes, flushes, _] = target.counts();
    assert_eq!(
        (writes, flushes),
        (journal_blocks.len() - 1 + flush_limit, flush_limit)
    );

    target.writable.store(false, Ordering::SeqCst);
    let reopened = Filesystem::mount_lazy(target.clone()).unwrap();
    assert_ne!(
        reopened.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    assert!(reopened.csum.verify_superblock(&reopened.sb.raw));
    let cursor = read_checked_recovery_superblock(&reopened)
        .unwrap()
        .unwrap();
    assert_eq!(
        (cursor.start, cursor.sequence),
        (start, transaction.sequence)
    );
    assert!(cursor.uses_csum_v3() && cursor.uses_64bit());
    let mut inspection = cursor.clone();
    if start == 0 {
        let actual = crate::journal::walk(&reopened, &cursor).unwrap();
        assert!(
            actual.writes.is_empty() && actual.revokes.is_empty() && actual.next_sequence.is_none()
        );
        // Inspect the unpublished log with a cursor kept only in memory.
        inspection.start = 1;
    }
    let logged = crate::journal::walk(&reopened, &inspection).unwrap();
    assert_eq!(logged.last_commit, transaction.sequence);
    assert!(logged.revokes.is_empty());
    let inode = reopened
        .read_inode_verified(reopened.sb.journal_inode)
        .unwrap()
        .0;
    assert_eq!(logged.writes.len(), transaction.writes.len());
    for (tag, planned) in logged.writes.iter().zip(&transaction.writes) {
        assert_eq!(tag.fs_block, planned.fs_block);
        let physical = journal_block_to_physical(&reopened, &inode, tag.journal_block)
            .unwrap()
            .unwrap();
        let mut bytes = reopened.read_block(physical).unwrap();
        if tag.flags & crate::journal::TAG_ESCAPED != 0 {
            bytes[..4].copy_from_slice(&crate::jbd2::JBD2_MAGIC_NUMBER.to_be_bytes());
        }
        let mut expected = planned.bytes.clone();
        if tag.fs_block == 0 {
            crate::journal_apply::set_needs_recovery_in(&mut expected[1024..2048], true);
        }
        assert_eq!(bytes, expected, "journaled block {}", tag.fs_block);
    }

    let interrupted = target.bytes();
    let mut marked = original.to_vec();
    crate::journal_apply::set_needs_recovery_in(&mut marked[1024..2048], true);
    let changes: Vec<_> = interrupted
        .chunks_exact(4096)
        .zip(marked.chunks_exact(4096))
        .enumerate()
        .filter_map(|(i, (actual, expected))| (actual != expected).then_some(i as u64))
        .collect();
    assert_eq!(changes, journal_blocks[usize::from(start == 0)..]);
    println!(
        "{name} content: {writes} writes, {flushes} flushes, sequence {}, cursor {}, journal differences {changes:?}",
        cursor.sequence, cursor.start
    );
    interrupted
}
