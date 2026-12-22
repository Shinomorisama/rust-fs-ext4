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
fn strict_casefold_failed_checked_write_keeps_pre_write_ownership() {
    strict_copy_checked_mount_step(StrictCopyStep::FailedWrite(ContentCut::BeforePublication));
}

#[test]
fn strict_casefold_failed_checkpoint_preserves_published_write() {
    strict_copy_checked_mount_step(StrictCopyStep::FailedWrite(ContentCut::AfterPublication));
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
    strict_copy_checked_mount_step(StrictCopyStep::CallbackGuards);
}

fn strict_copy_flush_and_finish(
    fs: Filesystem,
    dev: &Device,
    child: InodeRef,
    sequence: u32,
    failed_flush: bool,
) {
    use crate::jbd2::read_checked_recovery_superblock;

    let counts = dev.counts();
    let bytes = dev.bytes();
    if failed_flush {
        dev.fail_flush.store(counts[2] + 1, Ordering::SeqCst);
    }
    let mut context = fs.chmod_operation().unwrap();
    fs.live_inode(child).unwrap();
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
    let owners = strict_copy_measure_scan(&dev, "clean_preflight", || {
        ownership::build(&fs, &empty, limits)
    });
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
    let (fs, _) = Filesystem::mount_strict_copy_checked(dev.clone(), PARENT).unwrap();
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

fn open_strict_copy_callbacks(
    device: &Arc<Device>,
    with_flush: bool,
) -> Result<StrictCallbackSession<Arc<Device>>> {
    let cfg = strict_copy_callback_config(device, with_flush);
    unsafe { StrictCallbackSession::mount(Box::new(device.clone()), cfg, b"/fold_small") }
}

fn strict_copy_callback_config(
    device: &Device,
    with_flush: bool,
) -> crate::capi::fs_ext4_blockdev_cfg_t {
    use crate::capi::fs_ext4_blockdev_cfg_t;
    use std::ffi::c_void;

    unsafe extern "C" fn read(ctx: *mut c_void, out: *mut c_void, at: u64, len: u64) -> i32 {
        let device = unsafe { &*ctx.cast::<Arc<Device>>() };
        let out = unsafe { std::slice::from_raw_parts_mut(out.cast(), len as usize) };
        i32::from(device.read_at(at, out).is_err())
    }

    unsafe extern "C" fn write(ctx: *mut c_void, bytes: *const c_void, at: u64, len: u64) -> i32 {
        let device = unsafe { &*ctx.cast::<Arc<Device>>() };
        let bytes = unsafe { std::slice::from_raw_parts(bytes.cast(), len as usize) };
        i32::from(device.write_at(at, bytes).is_err())
    }

    unsafe extern "C" fn flush(ctx: *mut c_void) -> i32 {
        let device = unsafe { &*ctx.cast::<Arc<Device>>() };
        i32::from(device.flush().is_err())
    }

    fs_ext4_blockdev_cfg_t {
        context: std::ptr::null_mut(),
        size_bytes: device.size_bytes(),
        block_size: 0,
        read: Some(read),
        write: Some(write),
        flush: with_flush.then_some(flush),
    }
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_binds_one_created_file() {
    winfsp_copy_probe_check(WinFspProbeStep::Create);
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_reopens_the_bound_file() {
    winfsp_copy_probe_check(WinFspProbeStep::Reopen);
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_grows_the_reopened_file() {
    winfsp_copy_probe_check(WinFspProbeStep::Resize);
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_writes_the_reopened_file() {
    winfsp_copy_probe_check(WinFspProbeStep::Write);
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_sets_the_reopened_file_mtime() {
    winfsp_copy_probe_check(WinFspProbeStep::ModificationTime);
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_flushes_and_releases_the_copy() {
    winfsp_copy_probe_check(WinFspProbeStep::FlushAndRelease { fail_flush: false });
}

#[cfg(feature = "winfsp-copy-probe")]
#[test]
fn winfsp_copy_probe_keeps_recovery_after_failed_flush() {
    winfsp_copy_probe_check(WinFspProbeStep::FlushAndRelease { fail_flush: true });
}

#[cfg(feature = "winfsp-copy-probe")]
enum WinFspProbeStep {
    Create,
    Reopen,
    Resize,
    Write,
    ModificationTime,
    FlushAndRelease { fail_flush: bool },
}

#[cfg(feature = "winfsp-copy-probe")]
fn winfsp_copy_probe_check(step: WinFspProbeStep) {
    use crate::fs::WinFspCopyProbe;
    use crate::jbd2::read_checked_recovery_superblock;
    use std::io::Write;

    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE").unwrap();
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(fixture).unwrap();
    let device = strict_content_device(&original, true);
    let other_device = strict_content_device(&original, true);
    let mount = |device: &Arc<Device>| unsafe {
        WinFspCopyProbe::mount(
            Box::new(device.clone()),
            strict_copy_callback_config(device, true),
        )
    };
    let mut session = mount(&device).unwrap();
    let mut other = mount(&other_device).unwrap();
    assert_eq!(Arc::strong_count(&device), 2);
    if matches!(step, WinFspProbeStep::Create) {
        let before = device.counts();
        let (root, root_attr) = session.stat_directory(b"/").unwrap();
        let (parent, parent_attr) = session.stat_directory(b"/fold_small").unwrap();
        assert!(root_attr.is_dir() && parent_attr.is_dir());
        assert_eq!(root, InodeRef::new(2, root_attr.generation));
        assert_eq!(parent, InodeRef::new(13, parent_attr.generation));
        assert!(matches!(
            session.stat_directory(b"/fold_large"),
            Err(Error::NotFound)
        ));
        assert_eq!(device.counts()[1..3], before[1..3]);
    }
    let before_create = device.counts();
    assert!(matches!(
        session.reopen(b"copy-probe.bin"),
        Err(Error::NotFound)
    ));
    assert_eq!(device.counts(), before_create);
    let (file, attr) = session.create().unwrap();
    let (other_file, _) = other.create().unwrap();
    assert_eq!(file.inode().ino, other_file.inode().ino);
    assert_eq!(file.inode().generation, Some(attr.generation));
    assert!(attr.is_file());
    assert_eq!(
        (attr.mode & 0o777, attr.size, attr.blocks, attr.links_count),
        (0o644, 0, 0, 1)
    );
    assert_eq!(session.stat(&file).unwrap().generation, attr.generation);

    let file = if !matches!(step, WinFspProbeStep::Create) {
        let created = file.inode();
        drop(file);
        let before = device.counts();
        let (reopened, reopened_attr) = session.reopen(b"copy-probe.bin").unwrap();
        assert_eq!(reopened.inode(), created);
        assert_eq!(reopened_attr.generation, attr.generation);
        assert_eq!(
            (
                reopened_attr.mode,
                reopened_attr.size,
                reopened_attr.blocks,
                reopened_attr.links_count
            ),
            (attr.mode, attr.size, attr.blocks, attr.links_count)
        );
        assert_eq!(
            session.reopen(b"Copy-Probe.bin").unwrap().0.inode(),
            created
        );
        for name in [b"README".as_slice(), b"missing", b".", b".."] {
            assert!(matches!(session.reopen(name), Err(Error::NotFound)));
        }
        assert!(matches!(
            session.reopen(b"fold_small/copy-probe.bin"),
            Err(Error::InvalidArgument(_))
        ));
        assert_eq!(device.counts()[1..3], before[1..3]);
        reopened
    } else {
        file
    };

    let before = device.counts();
    let other_before = other_device.counts();
    assert!(matches!(session.create(), Err(Error::AlreadyExists)));
    assert!(matches!(session.stat(&other_file), Err(Error::Stale)));
    assert!(matches!(other.stat(&file), Err(Error::Stale)));
    let size = if matches!(
        step,
        WinFspProbeStep::Resize
            | WinFspProbeStep::Write
            | WinFspProbeStep::ModificationTime
            | WinFspProbeStep::FlushAndRelease { .. }
    ) {
        assert!(matches!(
            session.resize_empty(&other_file, 5123),
            Err(Error::Stale)
        ));
        assert!(matches!(other.resize_empty(&file, 5123), Err(Error::Stale)));
        5123
    } else {
        0
    };
    assert_eq!(device.counts(), before);
    assert_eq!(other_device.counts(), other_before);
    if size != 0 {
        let grown = session.resize_empty(&file, size).unwrap();
        assert_eq!((grown.size, grown.blocks, grown.links_count), (size, 0, 1));
        assert_eq!(
            (grown.generation, grown.mode, grown.block),
            (attr.generation, attr.mode, attr.block)
        );
    }
    let (expected, sectors) = if matches!(
        step,
        WinFspProbeStep::Write
            | WinFspProbeStep::ModificationTime
            | WinFspProbeStep::FlushAndRelease { .. }
    ) {
        let payload: Vec<_> = (0..size).map(|i| ((i * 29 + 7) % 256) as u8).collect();
        let before = device.counts();
        assert!(matches!(
            session.write_sparse(&other_file, &payload),
            Err(Error::Stale)
        ));
        assert!(matches!(
            other.write_sparse(&file, &payload),
            Err(Error::Stale)
        ));
        assert_eq!(device.counts(), before);
        assert_eq!(other_device.counts(), other_before);
        let written = session.write_sparse(&file, &payload).unwrap();
        assert_eq!(
            (written.size, written.blocks, written.links_count),
            (size, 16, 1)
        );
        assert_eq!(
            (written.generation, written.mode),
            (attr.generation, attr.mode)
        );
        (payload, 16)
    } else {
        (vec![0; size as usize], 0)
    };

    let before_mtime = if matches!(
        step,
        WinFspProbeStep::ModificationTime | WinFspProbeStep::FlushAndRelease { .. }
    ) {
        let (seconds, nanos) = STRICT_COPY_MTIME;
        let attr = session.stat(&file).unwrap();
        assert_ne!((attr.mtime, attr.mtime_nsec), STRICT_COPY_MTIME);
        let counts = device.counts();
        assert!(matches!(
            session.set_mtime(&other_file, seconds, nanos),
            Err(Error::Stale)
        ));
        assert!(matches!(
            other.set_mtime(&file, seconds, nanos),
            Err(Error::Stale)
        ));
        assert_eq!(device.counts(), counts);
        assert_eq!(other_device.counts(), other_before);
        let updated = session.set_mtime(&file, seconds, nanos).unwrap();
        assert_eq!((updated.mtime, updated.mtime_nsec), STRICT_COPY_MTIME);
        assert_eq!(
            (updated.atime, updated.atime_nsec),
            (attr.atime, attr.atime_nsec)
        );
        assert_eq!(
            (
                updated.generation,
                updated.size,
                updated.blocks,
                updated.block
            ),
            (attr.generation, attr.size, attr.blocks, attr.block)
        );
        Some(attr)
    } else {
        None
    };

    let recover = features::Incompat::RECOVER.bits();
    let failed_flush = matches!(step, WinFspProbeStep::FlushAndRelease { fail_flush: true });
    let before_flush = if let WinFspProbeStep::FlushAndRelease { fail_flush } = step {
        let journal = read_checked_recovery_superblock(&session.session.fs)
            .unwrap()
            .unwrap();
        assert!(journal.is_clean());
        let assert_recovery_required = || {
            let sb = Superblock::read(device.as_ref()).unwrap();
            assert_ne!(sb.feature_incompat & recover, 0);
            assert!(!sb.is_clean());
        };
        assert_recovery_required();
        let bytes = device.bytes();
        let counts = device.counts();
        if fail_flush {
            device.fail_flush.store(counts[2] + 1, Ordering::SeqCst);
            assert!(matches!(
                session.flush(),
                Err(Error::Io(error)) if error.to_string() == "flush callback returned 1"
            ));
            assert!(session.session.fs.operation_failed.load(Ordering::SeqCst));
        } else {
            session.flush().unwrap();
        }
        assert_eq!(device.counts()[1..3], [counts[1], counts[2] + 1]);
        assert!(device.bytes() == bytes);
        let flushed = read_checked_recovery_superblock(&session.session.fs)
            .unwrap()
            .unwrap();
        assert_eq!((flushed.sequence, flushed.start), (journal.sequence, 0));
        assert_recovery_required();
        Some((bytes, journal.sequence))
    } else {
        None
    };

    let before_finish = device.counts();
    let finish = session.finish();
    if failed_flush {
        assert!(matches!(finish, Err(Error::ReadOnly)));
        assert_eq!(device.counts(), before_finish);
    } else {
        finish.unwrap();
    }
    assert_eq!(Arc::strong_count(&device), 1);
    assert!(matches!(other.stat(&file), Err(Error::Stale)));
    assert_eq!(other_device.counts(), other_before);
    other.finish().unwrap();
    assert_eq!(Arc::strong_count(&other_device), 1);

    device.writable.store(false, Ordering::SeqCst);
    let cold = Filesystem::mount_lazy(device.clone()).unwrap();
    assert_eq!(cold.sb.is_clean(), !failed_flush);
    assert_eq!(cold.sb.feature_incompat & recover != 0, failed_flush);
    let released_image = device.bytes();
    if let Some((bytes, sequence)) = before_flush {
        let journal = read_checked_recovery_superblock(&cold).unwrap().unwrap();
        assert_eq!((journal.sequence, journal.start), (sequence, 0));
        if failed_flush {
            assert!(released_image == bytes);
            println!("WinFsp copy probe flush failure: reopened inode {} generation {}, journal sequence {sequence}, cursor 0, callback error propagated, finish refused with zero cleanup writes or flushes, recovery marker retained", file.inode().ino, attr.generation);
        } else {
            assert!(
                released_image[..1024] == bytes[..1024] && released_image[2048..] == bytes[2048..]
            );
            println!("WinFsp copy probe flush and release: reopened inode {} generation {}, journal sequence {sequence}, cursor 0, explicit flush made zero writes and one flush, clean finish changed only the superblock", file.inode().ino, attr.generation);
        }
    }
    let parent = cold.lookup_path_bytes(b"/fold_small").unwrap();
    let alias = cold.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    assert_eq!(
        (alias.inode, alias.name.as_slice()),
        (file.inode().ino, b"Copy-Probe.bin".as_slice())
    );
    let released = cold.stat_ino(file.inode()).unwrap();
    assert_eq!(
        (released.generation, released.size, released.blocks),
        (attr.generation, size, sectors)
    );
    if size != 0 {
        let mut payload = vec![0xff; size as usize];
        assert_eq!(
            cold.read_ino(file.inode(), 0, &mut payload).unwrap(),
            payload.len()
        );
        assert_eq!(payload, expected);
    }
    let output = std::path::Path::new(&output);
    let phase = match step {
        WinFspProbeStep::Create => "driver-probe-create",
        WinFspProbeStep::Reopen => "driver-probe-reopen",
        WinFspProbeStep::Resize => "driver-probe-grown",
        WinFspProbeStep::Write => "driver-probe-written",
        WinFspProbeStep::ModificationTime => "driver-probe-timestamp",
        WinFspProbeStep::FlushAndRelease { fail_flush: true } => "driver-probe-flush-failed",
        WinFspProbeStep::FlushAndRelease { fail_flush: false } => "driver-probe-flushed",
    };
    if let Some(before) = before_mtime {
        assert_eq!((released.mtime, released.mtime_nsec), STRICT_COPY_MTIME);
        assert_eq!(
            (released.atime, released.atime_nsec, released.block),
            (before.atime, before.atime_nsec, before.block)
        );
        let atime_ns = i128::from(before.atime) * 1_000_000_000 + i128::from(before.atime_nsec);
        std::fs::write(
            output.join(format!("{phase}-before.json")),
            format!("{{\"atime_ns\":{atime_ns}}}\n"),
        )
        .unwrap();
    }

    let path = output.join(format!("{phase}.img"));
    let mut image = std::fs::File::create_new(path).unwrap();
    image.write_all(&released_image).unwrap();
    image.sync_all().unwrap();
    match step {
        WinFspProbeStep::Create => println!("WinFsp copy probe: inode {} generation {}, repeated create and foreign file handle performed zero device I/O, finish released its context", file.inode().ino, attr.generation),
        WinFspProbeStep::Reopen => println!("WinFsp copy probe reopen: inode {} generation {}, case variant and stored name matched, unrelated names and foreign handles refused with zero writes or flushes", file.inode().ino, attr.generation),
        WinFspProbeStep::Resize => println!("WinFsp copy probe resize: reopened inode {} generation {}, size {size}, zero data blocks, foreign resize refused with zero device I/O", file.inode().ino, attr.generation),
        WinFspProbeStep::Write => println!("WinFsp copy probe write: reopened inode {} generation {}, {size} bytes in two data blocks, foreign write refused with zero device I/O", file.inode().ino, attr.generation),
        WinFspProbeStep::ModificationTime => {
            let (seconds, nanos) = STRICT_COPY_MTIME;
            println!("WinFsp copy probe mtime: reopened inode {} generation {}, mtime {seconds}.{nanos:09}, access time and payload preserved, foreign update refused with zero device I/O", file.inode().ino, attr.generation);
        }
        WinFspProbeStep::FlushAndRelease { .. } => {}
    }
}

#[test]
fn strict_copy_callback_session_checks_mount_and_release() {
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let original = std::fs::read(fixture).unwrap();
    let recover = features::Incompat::RECOVER.bits();

    let device = strict_content_device(&original, true);
    let mounted = open_strict_copy_callbacks(&device, true).unwrap();
    assert_eq!(Arc::strong_count(&device), 2);
    assert_eq!(device.counts()[1..3], [2, 2]);
    assert_ne!(
        Superblock::read(device.as_ref()).unwrap().feature_incompat & recover,
        0
    );
    mounted.flush().unwrap();
    assert_eq!(device.counts()[1..3], [2, 3]);
    assert_ne!(
        Superblock::read(device.as_ref()).unwrap().feature_incompat & recover,
        0
    );
    mounted.finish().unwrap();
    assert_eq!(device.counts()[1..3], [4, 6]);
    assert_eq!(Arc::strong_count(&device), 1);
    assert!(device.bytes() == original);

    for finish_flush in [false, true] {
        let device = strict_content_device(&original, true);
        let mounted = open_strict_copy_callbacks(&device, true).unwrap();
        assert_eq!(Arc::strong_count(&device), 2);
        let marked = device.bytes();
        device.fail_flush.store(3, Ordering::SeqCst);
        let error = if finish_flush {
            mounted.finish().unwrap_err()
        } else {
            let error = mounted.flush().unwrap_err();
            assert!(matches!(mounted.finish(), Err(Error::ReadOnly)));
            error
        };
        assert!(
            matches!(error, Error::Io(error) if error.to_string() == "flush callback returned 1")
        );
        assert_eq!(device.counts()[1..3], [2, 3]);
        assert_eq!(Arc::strong_count(&device), 1);
        assert!(device.bytes() == marked);
        let failed = Superblock::read(device.as_ref()).unwrap();
        assert!(!failed.is_clean());
        assert_ne!(failed.feature_incompat & recover, 0);
    }

    let mut pending = original.clone();
    crate::journal_apply::set_needs_recovery_in(&mut pending[1024..2048], true);
    let device = strict_content_device(&pending, true);
    assert!(matches!(
        open_strict_copy_callbacks(&device, true),
        Err(Error::Unsupported(
            "strict copy requires a clean casefold profile"
        ))
    ));
    assert_eq!(device.counts()[1..3], [0, 0]);
    assert_eq!(Arc::strong_count(&device), 1);
    assert!(device.bytes() == pending);

    let device = strict_content_device(&original, true);
    assert!(
        matches!(open_strict_copy_callbacks(&device, false), Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput)
    );
    assert_eq!(device.counts()[..3], [0, 0, 0]);
    assert_eq!(Arc::strong_count(&device), 1);
    assert!(device.bytes() == original);
    println!("Strict callback session: byte-identical finish, faults retained recovery with zero cleanup writes, refusals performed zero writes or flushes, context released");
}

#[test]
fn strict_copy_callback_session_creates_a_bound_file() {
    use crate::jbd2::read_checked_recovery_superblock;
    use std::io::Write;

    const NAME: &[u8] = b"Copy-Probe.bin";
    const ALIAS: &[u8] = b"copy-probe.bin";
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(fixture).unwrap();
    let device = strict_content_device(&original, true);
    let mounted = open_strict_copy_callbacks(&device, true).unwrap();
    let journal = || {
        read_checked_recovery_superblock(&mounted.fs)
            .unwrap()
            .unwrap()
    };
    let sequence = journal().sequence;

    let before = device.counts();
    assert!(matches!(
        mounted.fs.apply_create("/fold_small/Copy-Probe.bin", 0o644),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));
    let active = mounted.fs.chmod_operation().unwrap();
    assert!(matches!(
        mounted.create(NAME, 0o644),
        Err(Error::Unsupported("filesystem operation already active"))
    ));
    drop(active);
    assert_eq!(device.counts()[1..3], before[1..3]);

    let child = mounted.create(NAME, 0o644).unwrap().identity;
    let generation = child.generation.unwrap();
    let after = device.counts();
    assert!(after[1] > before[1] && after[2] > before[2]);
    assert!(matches!(
        mounted.create(ALIAS, 0o644),
        Err(Error::AlreadyExists)
    ));
    assert_eq!(device.counts()[1..3], after[1..3]);
    let committed = journal();
    assert_eq!(
        (committed.sequence, committed.start),
        (sequence.wrapping_add(1), 0)
    );

    mounted.finish().unwrap();
    assert_eq!(Arc::strong_count(&device), 1);
    device.writable.store(false, Ordering::SeqCst);
    let cold = Filesystem::mount_lazy(device.clone()).unwrap();
    assert!(cold.sb.is_clean());
    assert_eq!(
        cold.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let parent = cold.lookup_path_bytes(b"/fold_small").unwrap();
    for name in [ALIAS, NAME] {
        let entry = cold.lookup_entry_at(parent, name).unwrap();
        assert_eq!((entry.inode, entry.name.as_slice()), (child.ino, NAME));
    }
    let attr = cold.stat_ino(child).unwrap();
    assert!(attr.is_file());
    assert_eq!((attr.size, attr.blocks, attr.links_count), (0, 0, 1));
    assert!(matches!(
        cold.stat_ino(InodeRef::new(child.ino, generation.wrapping_add(1))),
        Err(Error::Stale)
    ));

    let path = std::path::Path::new(&output).join("driver-callback-create.img");
    let mut file = std::fs::File::create_new(path).unwrap();
    file.write_all(&device.bytes()).unwrap();
    file.sync_all().unwrap();
    println!("Strict callback create: inode {} generation {generation}, one transaction, duplicate refused with zero writes and flushes", child.ino);
}

#[test]
fn strict_copy_callback_session_grows_the_bound_file() {
    use crate::jbd2::read_checked_recovery_superblock;
    use std::io::Write;

    const SIZE: u64 = 5123;
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(fixture).unwrap();
    let device = strict_content_device(&original, true);
    let mounted = open_strict_copy_callbacks(&device, true).unwrap();
    let journal = || {
        read_checked_recovery_superblock(&mounted.fs)
            .unwrap()
            .unwrap()
    };
    let start = journal().sequence;
    let file = mounted.create(b"Copy-Probe.bin", 0o644).unwrap();
    let child = file.identity;
    let generation = child.generation.unwrap();
    let created = mounted.fs.stat_ino(child).unwrap();
    assert_eq!(
        (created.size, created.blocks, created.links_count),
        (0, 0, 1)
    );
    assert_eq!(
        (journal().sequence, journal().start),
        (start.wrapping_add(1), 0)
    );

    let before = device.counts();
    for invalid in [
        InodeRef::new(child.ino, generation.wrapping_add(1)),
        InodeRef::any(child.ino),
    ] {
        assert!(matches!(
            file.resize_empty(invalid, SIZE),
            Err(Error::Stale)
        ));
    }
    assert!(matches!(
        mounted.fs.apply_truncate_ino(child, SIZE),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));
    assert_eq!(device.counts()[1..3], before[1..3]);

    file.resize_empty(child, SIZE).unwrap();
    assert_eq!(device.counts()[1..3], [before[1] + 7, before[2] + 4]);
    let grown = mounted.fs.stat_ino(child).unwrap();
    assert_eq!((grown.size, grown.blocks, grown.links_count), (SIZE, 0, 1));
    assert_eq!(grown.block, created.block);
    let committed = journal();
    assert_eq!(
        (committed.sequence, committed.start),
        (start.wrapping_add(2), 0)
    );
    mounted.finish().unwrap();
    assert_eq!(Arc::strong_count(&device), 1);

    device.writable.store(false, Ordering::SeqCst);
    let cold = Filesystem::mount_lazy(device.clone()).unwrap();
    assert!(cold.sb.is_clean());
    assert_eq!(
        cold.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let parent = cold.lookup_path_bytes(b"/fold_small").unwrap();
    let alias = cold.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    assert_eq!(
        (alias.inode, alias.name.as_slice()),
        (child.ino, b"Copy-Probe.bin".as_slice())
    );
    let mut payload = vec![0xff; SIZE as usize];
    assert_eq!(
        cold.read_ino(child, 0, &mut payload).unwrap(),
        payload.len()
    );
    assert!(payload.iter().all(|&byte| byte == 0));

    let path = std::path::Path::new(&output).join("driver-callback-grown.img");
    let mut image = std::fs::File::create_new(path).unwrap();
    image.write_all(&device.bytes()).unwrap();
    image.sync_all().unwrap();
    println!("Strict callback resize: inode {} generation {generation}, size {SIZE}, zero sectors, stale and wildcard refused with zero writes and flushes", child.ino);
}

#[test]
fn strict_copy_callback_session_writes_the_bound_file() {
    strict_copy_callback_copy(CallbackCopyStep::Write);
}

#[test]
fn strict_copy_callback_session_sets_the_bound_file_mtime() {
    strict_copy_callback_copy(CallbackCopyStep::ModificationTime);
}

#[test]
fn strict_copy_callback_session_flushes_and_releases_the_copy() {
    strict_copy_callback_copy(CallbackCopyStep::FlushAndRelease { fail_flush: false });
}

#[test]
fn strict_copy_callback_session_keeps_recovery_after_failed_flush() {
    strict_copy_callback_copy(CallbackCopyStep::FlushAndRelease { fail_flush: true });
}

enum CallbackCopyStep {
    Write,
    ModificationTime,
    FlushAndRelease { fail_flush: bool },
}

fn strict_copy_callback_copy(step: CallbackCopyStep) {
    use crate::jbd2::read_checked_recovery_superblock;
    use std::io::Write;

    let payload: Vec<_> = (0..5123).map(|i| ((i * 29 + 7) % 256) as u8).collect();
    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the populated pre-create image");
    let output = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_CONTENT_OUTPUT").unwrap();
    let original = std::fs::read(fixture).unwrap();
    let device = strict_content_device(&original, true);
    let mounted = open_strict_copy_callbacks(&device, true).unwrap();
    let file = mounted.create(b"Copy-Probe.bin", 0o644).unwrap();
    let child = file.identity;
    let generation = child.generation.unwrap();
    file.resize_empty(child, payload.len() as u64).unwrap();
    let before_journal = read_checked_recovery_superblock(&mounted.fs)
        .unwrap()
        .unwrap();
    let before_sb = Superblock::read(device.as_ref()).unwrap();
    let before = device.counts();
    for invalid in [
        InodeRef::new(child.ino, generation.wrapping_add(1)),
        InodeRef::any(child.ino),
    ] {
        assert!(matches!(
            file.write_sparse(invalid, &payload),
            Err(Error::Stale)
        ));
    }
    assert!(matches!(
        mounted.fs.apply_pwrite_ino(child, 0, &payload),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));
    assert_eq!(device.counts()[1..3], before[1..3]);

    file.write_sparse(child, &payload).unwrap();
    let committed = read_checked_recovery_superblock(&mounted.fs)
        .unwrap()
        .unwrap();
    assert_eq!(
        (committed.sequence, committed.start),
        (before_journal.sequence.wrapping_add(1), 0)
    );
    let after_sb = Superblock::read(device.as_ref()).unwrap();
    assert_eq!(
        (after_sb.free_blocks_count, after_sb.free_inodes_count),
        (before_sb.free_blocks_count - 2, before_sb.free_inodes_count)
    );
    let before_mtime = if !matches!(step, CallbackCopyStep::Write) {
        let (seconds, nanos) = STRICT_COPY_MTIME;
        let inode = mounted.fs.stat_ino(child).unwrap();
        assert_ne!((inode.mtime, inode.mtime_nsec), STRICT_COPY_MTIME);
        let counts = device.counts();
        for invalid in [
            InodeRef::new(child.ino, generation.wrapping_add(1)),
            InodeRef::any(child.ino),
        ] {
            assert!(matches!(
                file.set_mtime(invalid, seconds, nanos),
                Err(Error::Stale)
            ));
        }
        assert!(matches!(
            file.set_mtime(child, seconds, UTIME_OMIT),
            Err(Error::InvalidArgument(
                "strict copy requires a precise modification time"
            ))
        ));
        assert!(matches!(
            mounted.fs.apply_utimens_ino(child, 0, UTIME_OMIT, seconds, nanos),
            Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
        ));
        assert_eq!(device.counts()[1..3], counts[1..3]);

        file.set_mtime(child, seconds, nanos).unwrap();
        assert_eq!(device.counts()[1..3], [counts[1] + 7, counts[2] + 4]);
        let journal = read_checked_recovery_superblock(&mounted.fs)
            .unwrap()
            .unwrap();
        assert_eq!(
            (journal.sequence, journal.start),
            (committed.sequence.wrapping_add(1), 0)
        );
        let sb = Superblock::read(device.as_ref()).unwrap();
        assert_eq!(
            (sb.free_blocks_count, sb.free_inodes_count),
            (after_sb.free_blocks_count, after_sb.free_inodes_count)
        );
        Some(inode)
    } else {
        None
    };
    let recover = features::Incompat::RECOVER.bits();
    let failed_flush = matches!(step, CallbackCopyStep::FlushAndRelease { fail_flush: true });
    let before_flush = if let CallbackCopyStep::FlushAndRelease { fail_flush } = step {
        let journal = read_checked_recovery_superblock(&mounted.fs)
            .unwrap()
            .unwrap();
        assert!(journal.is_clean());
        let sb = Superblock::read(device.as_ref()).unwrap();
        assert_ne!(sb.feature_incompat & recover, 0);
        assert!(!sb.is_clean());
        let bytes = device.bytes();
        let counts = device.counts();

        if fail_flush {
            device.fail_flush.store(counts[2] + 1, Ordering::SeqCst);
            assert!(matches!(
                mounted.flush(),
                Err(Error::Io(error)) if error.to_string() == "flush callback returned 1"
            ));
            assert!(mounted.fs.operation_failed.load(Ordering::SeqCst));
        } else {
            mounted.flush().unwrap();
        }
        assert_eq!(device.counts()[1..3], [counts[1], counts[2] + 1]);
        assert!(device.bytes() == bytes);
        let flushed = read_checked_recovery_superblock(&mounted.fs)
            .unwrap()
            .unwrap();
        assert_eq!((flushed.sequence, flushed.start), (journal.sequence, 0));
        let sb = Superblock::read(device.as_ref()).unwrap();
        assert_ne!(sb.feature_incompat & recover, 0);
        assert!(!sb.is_clean());
        Some((bytes, journal.sequence))
    } else {
        None
    };
    let before_finish = device.counts();
    let finish = mounted.finish();
    if failed_flush {
        assert!(matches!(finish, Err(Error::ReadOnly)));
        assert_eq!(device.counts(), before_finish);
    } else {
        finish.unwrap();
        assert_eq!(
            device.counts()[1..3],
            [before_finish[1] + 2, before_finish[2] + 3]
        );
    }
    assert_eq!(Arc::strong_count(&device), 1);
    let released = device.bytes();

    device.writable.store(false, Ordering::SeqCst);
    let cold = Filesystem::mount_lazy(device.clone()).unwrap();
    assert_eq!(cold.sb.is_clean(), !failed_flush);
    assert_eq!(cold.sb.feature_incompat & recover != 0, failed_flush);
    if let Some((bytes, sequence)) = before_flush {
        let journal = read_checked_recovery_superblock(&cold).unwrap().unwrap();
        assert_eq!((journal.sequence, journal.start), (sequence, 0));
        if failed_flush {
            assert!(released == bytes);
            println!("Strict callback flush failure: inode {} generation {generation}, journal sequence {sequence}, cursor 0, callback error propagated, finish refused with zero cleanup writes or flushes, recovery marker retained", child.ino);
        } else {
            assert!(released[..1024] == bytes[..1024] && released[2048..] == bytes[2048..]);
            println!("Strict callback flush and release: inode {} generation {generation}, journal sequence {sequence}, cursor 0, explicit flush made zero writes and one flush, clean finish changed only the superblock", child.ino);
        }
    }
    let parent = cold.lookup_path_bytes(b"/fold_small").unwrap();
    let alias = cold.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    assert_eq!(
        (alias.inode, alias.name.as_slice()),
        (child.ino, b"Copy-Probe.bin".as_slice())
    );
    let attr = cold.stat_ino(child).unwrap();
    assert_eq!((attr.size, attr.blocks, attr.links_count), (5123, 16, 1));
    let mut actual = vec![0; payload.len()];
    assert_eq!(cold.read_ino(child, 0, &mut actual).unwrap(), payload.len());
    assert_eq!(actual, payload);

    let output = std::path::Path::new(&output);
    let name = if let Some(before) = before_mtime {
        let (seconds, nanos) = STRICT_COPY_MTIME;
        assert_eq!((attr.mtime, attr.mtime_nsec), STRICT_COPY_MTIME);
        assert_eq!(
            (attr.atime, attr.atime_nsec, attr.block),
            (before.atime, before.atime_nsec, before.block)
        );
        let atime_ns = i128::from(before.atime) * 1_000_000_000 + i128::from(before.atime_nsec);
        let name = match step {
            CallbackCopyStep::FlushAndRelease { fail_flush: true } => {
                "driver-callback-flush-failed"
            }
            CallbackCopyStep::FlushAndRelease { fail_flush: false } => "driver-callback-flushed",
            _ => {
                println!("Strict callback mtime: inode {} generation {generation}, mtime {seconds}.{nanos:09}, atime and payload preserved, stale and wildcard refused with zero writes and flushes", child.ino);
                "driver-callback-timestamp"
            }
        };
        std::fs::write(
            output.join(format!("{name}-before.json")),
            format!("{{\"atime_ns\":{atime_ns}}}\n"),
        )
        .unwrap();
        name
    } else {
        println!("Strict callback write: inode {} generation {generation}, 5123 bytes, two data blocks, stale and wildcard refused with zero writes and flushes", child.ino);
        "driver-callback-written"
    };
    let path = output.join(format!("{name}.img"));
    let mut image = std::fs::File::create_new(path).unwrap();
    image.write_all(&released).unwrap();
    image.sync_all().unwrap();
}

enum StrictCopyStep {
    Create,
    Resize,
    Write,
    FailedWrite(ContentCut),
    ModificationTime,
    FlushAndRelease { fail_flush: bool },
    CallbackGuards,
}

fn strict_copy_checked_mount_step(step: StrictCopyStep) {
    use crate::fs::STRICT_COPY_OWNERSHIP_LIMITS;
    use crate::jbd2::read_checked_recovery_superblock;
    use crate::ownership::{build_in_operation, InodeOwner};
    use std::io::Write;

    const PARENT: &[u8] = b"/fold_small";
    const NAME: &[u8] = b"Copy-Probe.bin";
    const ALIAS: &[u8] = b"copy-probe.bin";
    const GROWN_SIZE: u64 = 5123;
    let (transactions, output_name) = match step {
        StrictCopyStep::Create => (1, "driver-checked-create"),
        StrictCopyStep::Resize => (2, "driver-create-grown"),
        StrictCopyStep::Write => (3, "driver-copy-content"),
        StrictCopyStep::FailedWrite(ContentCut::BeforePublication) => {
            (2, "driver-failed-checked-write")
        }
        StrictCopyStep::FailedWrite(ContentCut::AfterPublication) => {
            (2, "driver-failed-checked-checkpoint")
        }
        StrictCopyStep::ModificationTime => (4, "driver-copy-timestamp"),
        StrictCopyStep::FlushAndRelease { fail_flush: false } => (4, "driver-copy-flushed"),
        StrictCopyStep::FlushAndRelease { fail_flush: true } => (4, "driver-copy-flush-failed"),
        StrictCopyStep::CallbackGuards => (4, "driver-copy-callbacks"),
    };
    let separate_callbacks = matches!(step, StrictCopyStep::CallbackGuards);
    let update_mtime = matches!(
        step,
        StrictCopyStep::ModificationTime
            | StrictCopyStep::FlushAndRelease { .. }
            | StrictCopyStep::CallbackGuards
    );
    let failure = match step {
        StrictCopyStep::FailedWrite(cut) => Some(cut),
        _ => None,
    };
    let write_content = matches!(step, StrictCopyStep::Write) || failure.is_some() || update_mtime;
    let check_committed = matches!(step, StrictCopyStep::Write) || failure.is_some();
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
    let start = std::time::Instant::now();
    let (fs, parent_ref) = Filesystem::mount_strict_copy_checked(dev.clone(), PARENT).unwrap();
    println!(
        "Strict ownership mount: blocks={} inodes={} allocated_inodes={} allocated_blocks={} device_reads={} elapsed_us={}",
        fs.sb.blocks_count,
        fs.sb.inodes_count,
        fs.sb.inodes_count - fs.sb.free_inodes_count,
        fs.sb.blocks_count - fs.sb.free_blocks_count,
        dev.counts()[0],
        start.elapsed().as_micros(),
    );
    let journal_before = read_checked_recovery_superblock(&fs).unwrap().unwrap();
    let before = dev.counts();
    assert!(matches!(
        fs.apply_create("/fold_small/Copy-Probe.bin", 0o644),
        Err(Error::UnsupportedIncompat(bits)) if bits == features::Incompat::CASEFOLD.bits()
    ));

    let mut context = fs.chmod_operation().unwrap();
    let stamp = context.operation.stamp().unwrap();
    let parent = parent_ref.ino;
    let (dir, _) = fs.read_inode_verified(parent).unwrap();
    assert!(fs.linear_create_data_block(&dir).unwrap().is_some());
    let mut current = strict_copy_measure_scan(&dev, "create_current", || {
        build_in_operation(
            &fs,
            &BlockBuffer::new(fs.sb.block_size()),
            STRICT_COPY_OWNERSHIP_LIMITS,
            &context.operation,
        )
    });
    let initial_claims = current.claims.len();
    let initial_reads = current.charged_reads;
    let plan = fs.plan_create_at(parent_ref, NAME, 0o644).unwrap();
    let reads = dev.counts()[0];
    let (index, child) = strict_copy_predict_create_ownership(&fs, &context, &plan, &current);
    println!(
        "Strict ownership scoped create: inode={} added_inodes=1 added_blocks=0 device_reads={}",
        child.ino,
        dev.counts()[0] - reads,
    );
    let mut staged = strict_copy_measure_scan(&dev, "create_overlay", || {
        build_in_operation(
            &fs,
            &plan.buf,
            STRICT_COPY_OWNERSHIP_LIMITS,
            &context.operation,
        )
    });
    let create_reads = staged.charged_reads;
    let ino = plan.ino;
    assert_eq!(staged.inodes.remove(index), child);
    assert_eq!(staged.inodes, current.inodes);
    assert_eq!(staged.claims, current.claims);
    assert_eq!(staged.tree_records, current.tree_records);
    context.operation.check(stamp).unwrap();
    assert_eq!(dev.counts()[1..3], before[1..3]);

    assert_eq!(fs.commit_create_in(&mut context, plan).unwrap(), ino);
    assert!(matches!(context.operation.check(stamp), Err(Error::Stale)));
    current.inodes.insert(index, child);
    let mut view_stamp = context.operation.stamp().unwrap();
    if check_committed {
        strict_copy_check_committed_ownership(&fs, &context, &dev, &current, "create");
    }
    let child_ref = InodeRef::new(ino, child.generation);
    let (inode, _) = fs.live_inode(child_ref).unwrap();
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
        if separate_callbacks {
            assert!(matches!(
                fs.try_enter_operation(),
                Err(Error::Unsupported("filesystem operation already active"))
            ));
            context = strict_copy_next_guard(&fs, context);
        }
        context.operation.check(view_stamp).unwrap();
        let (inode, raw) = fs.live_inode(child_ref).unwrap();
        let resized = fs
            .build_sparse_grow_inode(ino, &inode, raw, GROWN_SIZE)
            .unwrap();
        let mut buf = BlockBuffer::new(fs.sb.block_size());
        fs.buffer_write_inode(&mut buf, ino, &resized).unwrap();
        let (table, _) = bgd::locate_inode(&fs.sb, &fs.groups, ino).unwrap();
        assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), [table]);

        let (staged_inode, staged_raw) = fs.buffered_inode_verified(&buf, ino).unwrap();
        assert_eq!(staged_raw, resized);
        assert_eq!(staged_inode.generation, child.generation);
        assert_eq!(staged_inode.block, inode.block);
        assert_eq!(
            (
                staged_inode.size,
                staged_inode.blocks,
                staged_inode.links_count
            ),
            (GROWN_SIZE, 0, 1)
        );
        let resized_owner = InodeOwner {
            size: staged_inode.size,
            ..current.inodes[index]
        };
        let grown = strict_copy_measure_scan(&dev, "resize_overlay", || {
            build_in_operation(&fs, &buf, STRICT_COPY_OWNERSHIP_LIMITS, &context.operation)
        });
        strict_copy_check_predicted_inode(&current, &grown, index, resized_owner);
        assert_eq!(grown.claims, current.claims);
        assert_eq!(grown.tree_records, current.tree_records);
        context.operation.check(view_stamp).unwrap();
        assert_eq!(dev.counts()[1..3], after[1..3]);
        fs.check_chmod_context(&context).unwrap();
        fs.commit_guarded_buffer(&mut context, buf).unwrap();
        assert!(matches!(
            context.operation.check(view_stamp),
            Err(Error::Stale)
        ));
        current.inodes[index] = resized_owner;
        view_stamp = context.operation.stamp().unwrap();
        if check_committed {
            strict_copy_check_committed_ownership(&fs, &context, &dev, &current, "resize");
        }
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
        if separate_callbacks {
            context = strict_copy_next_guard(&fs, context);
            let stamp = context.operation.stamp().unwrap();
            let counts = dev.counts();
            let image = dev.bytes();
            let stale = InodeRef::new(ino, child.generation.wrapping_add(1));
            assert!(matches!(
                strict_copy_stage_write(&fs, &context, stale, &expected),
                Err(Error::Stale)
            ));
            context.operation.check(stamp).unwrap();
            assert_eq!(dev.counts()[1..3], counts[1..3]);
            assert!(dev.bytes() == image);
            println!("stale write handle for inode {ino} refused before commit with zero writes and flushes");
            context = strict_copy_next_guard(&fs, context);
        }
        context.operation.check(view_stamp).unwrap();
        let before = dev.counts();
        let sb_before = Superblock::read(dev.as_ref()).unwrap();
        let write_started = std::time::Instant::now();
        let (buf, size) = strict_copy_stage_write(&fs, &context, child_ref, &expected).unwrap();
        assert_eq!(size, GROWN_SIZE);
        let reads = dev.counts()[0];
        let (updated, new_claims, [first, second]) =
            strict_copy_predict_write_ownership(&fs, &buf, &current, index);
        println!(
            "Strict ownership scoped write: inode={ino} added_blocks=2 metadata_reads=4 device_reads={}",
            dev.counts()[0] - reads,
        );
        let block_size = fs.sb.block_size() as usize;
        let (prefix, tail) = expected.split_at(block_size);
        assert_eq!(buf.dirty[&first], prefix);
        assert_eq!(buf.dirty[&second][..tail.len()], *tail);
        assert!(buf.dirty[&second][tail.len()..]
            .iter()
            .all(|&byte| byte == 0));

        let written = strict_copy_measure_scan(&dev, "write_overlay", || {
            build_in_operation(&fs, &buf, STRICT_COPY_OWNERSHIP_LIMITS, &context.operation)
        });
        let unchanged_claims = current.claims.len();
        let expected_records = current.tree_records + new_claims.len();
        let mut predicted_claims = current.claims.clone();
        predicted_claims.extend(new_claims);
        predicted_claims.sort_unstable_by_key(|claim| (claim.start, claim.end));
        strict_copy_check_predicted_inode(&current, &written, index, updated);
        assert_eq!(written.claims, predicted_claims);
        assert_eq!(written.tree_records, expected_records);

        context.operation.check(view_stamp).unwrap();
        assert_eq!(dev.counts()[1..3], before[1..3]);
        fs.check_chmod_context(&context).unwrap();
        let interrupted = failure.map(|cut| {
            let epoch = context.operation.status().epoch;
            let image = dev.bytes();
            // One descriptor and one commit record surround the staged blocks.
            // This device writes the bytes and then fails the callback.
            let log_writes = buf.dirty.len() + 2;
            let (writes, flushes, checkpoint) = match cut {
                ContentCut::BeforePublication => (log_writes, 0, None),
                ContentCut::AfterPublication => {
                    // The recovery marker and journal cursor precede the first home write.
                    let (&first, _) = buf.dirty.first_key_value().unwrap();
                    (log_writes + 3, 2, Some(first))
                }
            };
            dev.fail_write.store(before[1] + writes, Ordering::SeqCst);
            (epoch, image, log_writes, writes, flushes, checkpoint)
        });
        let commit = fs.commit_guarded_buffer(&mut context, buf);
        if let Some((epoch, pre_write, log_writes, writes, flushes, checkpoint)) = interrupted {
            assert!(
                matches!(commit, Err(Error::Io(error)) if error.to_string() == "injected write failure")
            );
            let status = context.operation.status();
            assert_eq!(status.health, Health::Faulted);
            assert_eq!(status.epoch, epoch + 1);
            assert!(matches!(
                context.operation.check(view_stamp),
                Err(Error::Corrupt("operation control faulted"))
            ));
            assert_eq!(
                dev.counts()[1..3],
                [before[1] + writes, before[2] + flushes]
            );
            assert_eq!(current.inodes[index].sectors, 0);
            assert_eq!(current.claims.len(), unchanged_claims);
            drop(context);
            assert!(matches!(
                fs.try_enter_operation(),
                Err(Error::Corrupt("operation control faulted"))
            ));
            assert!(matches!(fs.chmod_operation(), Err(Error::ReadOnly)));
            let counts = dev.counts();
            assert!(matches!(
                fs.finish(),
                Err(Error::Corrupt(
                    "private operation failed; reopen for recovery"
                ))
            ));
            assert_eq!(dev.counts()[1..3], counts[1..3]);
            let failed = strict_copy_verify_failed_write(
                &dev,
                &pre_write,
                journal_before.sequence.wrapping_add(transactions),
                log_writes,
                checkpoint,
            );
            assert_eq!(std::fs::read(fixture).unwrap(), original);
            let output = std::path::Path::new(&output).join(format!("{output_name}.img"));
            let mut image = std::fs::File::create_new(output).unwrap();
            image.write_all(&failed).unwrap();
            image.sync_all().unwrap();
            if let Some(block) = checkpoint {
                println!("Strict ownership failed checkpoint: old stamp invalidated, prediction unpublished, cursor 1, first target block {block}, recovery marker retained, zero finish writes or flushes");
            } else {
                println!("Strict ownership failed write: old stamp invalidated, prediction unpublished, cursor 0, recovery marker retained, zero finish writes or flushes");
            }
            return;
        }
        commit.unwrap();
        assert!(matches!(
            context.operation.check(view_stamp),
            Err(Error::Stale)
        ));
        current.inodes[index] = updated;
        current.claims = predicted_claims;
        current.tree_records = expected_records;
        view_stamp = context.operation.stamp().unwrap();
        assert_eq!(dev.counts()[2] - before[2], 4);
        println!(
            "Strict ownership checked write: device_reads={} elapsed_us={}",
            dev.counts()[0] - before[0],
            write_started.elapsed().as_micros(),
        );
        let sb_after = Superblock::read(dev.as_ref()).unwrap();
        assert_eq!(sb_after.free_blocks_count + 2, sb_before.free_blocks_count);
        assert_eq!(sb_after.free_inodes_count, sb_before.free_inodes_count);
        let alias = fs.lookup_entry_at(parent, ALIAS).unwrap();
        assert_eq!((alias.inode, alias.name.as_slice()), (ino, NAME));
        println!(
            "Private checked content write: inode {ino} generation {}, size {size}, sectors {sectors}, two new data blocks, {} unchanged claims, {} staged charged reads",
            child.generation, unchanged_claims, written.charged_reads,
        );
        if check_committed {
            strict_copy_check_committed_ownership(&fs, &context, &dev, &current, "write");
        }
    }

    let mut atime_before = None;
    if update_mtime {
        if separate_callbacks {
            context = strict_copy_next_guard(&fs, context);
        }
        let stamp = view_stamp;
        context.operation.check(stamp).unwrap();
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
        let timestamped = strict_copy_measure_scan(&dev, "timestamp_overlay", || {
            build_in_operation(&fs, &buf, STRICT_COPY_OWNERSHIP_LIMITS, &context.operation)
        });
        assert_eq!(timestamped.inodes, current.inodes);
        assert_eq!(timestamped.claims, current.claims);
        assert_eq!(timestamped.tree_records, current.tree_records);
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
    if !update_mtime {
        context.operation.check(view_stamp).unwrap();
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
    let explicit_flush = match step {
        StrictCopyStep::FlushAndRelease { fail_flush } => Some(fail_flush),
        StrictCopyStep::CallbackGuards => Some(false),
        _ => None,
    };
    if let Some(fail_flush) = explicit_flush {
        strict_copy_flush_and_finish(fs, &dev, child_ref, journal_after.sequence, fail_flush);
    } else {
        fs.finish().unwrap();
    }
    let failed_flush = explicit_flush == Some(true);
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
        initial_claims,
        initial_reads,
        create_reads,
    );
    match step {
        StrictCopyStep::FlushAndRelease { fail_flush: false } => {
            println!("Private checked flush and release: flush preserved journal state and clean finish passed");
        }
        StrictCopyStep::FlushAndRelease { fail_flush: true } => {
            println!("Private checked flush failure: finish refused, recovery marker retained, zero cleanup writes and flushes");
        }
        StrictCopyStep::CallbackGuards => {
            println!(
                "Private checked callback guards: inode {ino} generation {}, journal sequence {} -> {}, cursor {}",
                child.generation, journal_before.sequence, journal.sequence, journal.start
            );
        }
        _ => {}
    }
}

fn strict_copy_verify_failed_write(
    dev: &Arc<Device>,
    pre_write: &[u8],
    sequence: u32,
    log_writes: usize,
    checkpoint: Option<u64>,
) -> Vec<u8> {
    use crate::jbd2::{journal_block_to_physical, read_checked_recovery_superblock};

    dev.writable.store(false, Ordering::SeqCst);
    let reopened = Filesystem::mount_lazy(dev.clone()).unwrap();
    assert!(!reopened.sb.is_clean());
    assert_ne!(
        reopened.sb.feature_incompat & features::Incompat::RECOVER.bits(),
        0
    );
    let journal = read_checked_recovery_superblock(&reopened)
        .unwrap()
        .unwrap();
    assert_eq!(
        (journal.sequence, journal.start),
        (sequence, u32::from(checkpoint.is_some()))
    );

    // The failed write may leave bytes in the journal. Compare all other blocks.
    let (inode, _) = reopened
        .read_inode_verified(reopened.sb.journal_inode)
        .unwrap();
    let journal_blocks: Vec<_> = (usize::from(checkpoint.is_none())..=log_writes)
        .map(|block| {
            journal_block_to_physical(&reopened, &inode, block as u64)
                .unwrap()
                .unwrap()
        })
        .collect();
    let failed = dev.bytes();
    let block_size = reopened.sb.block_size() as usize;
    if let Some(block) = checkpoint {
        let replay = crate::journal::walk(&reopened, &journal).unwrap();
        assert_eq!(replay.last_commit, sequence);
        assert_eq!(replay.writes.len(), log_writes - 2);
        assert!(replay.revokes.is_empty());
        let first = &replay.writes[0];
        assert_eq!(first.fs_block, block);
        let physical = journal_block_to_physical(&reopened, &inode, first.journal_block)
            .unwrap()
            .unwrap();
        let mut logged = reopened.read_block(physical).unwrap();
        if first.flags & crate::journal::TAG_ESCAPED != 0 {
            logged[..4].copy_from_slice(&crate::jbd2::JBD2_MAGIC_NUMBER.to_be_bytes());
        }
        let start = block as usize * block_size;
        assert_eq!(failed[start..start + block_size], logged);
        assert_ne!(pre_write[start..start + block_size], logged);
    }
    let mut changes = 0;
    for (block, (before, after)) in pre_write
        .chunks_exact(block_size)
        .zip(failed.chunks_exact(block_size))
        .enumerate()
    {
        if before != after {
            assert!(
                journal_blocks.contains(&(block as u64)) || checkpoint == Some(block as u64),
                "changed block outside expected failure boundary: {block}"
            );
            changes += 1;
        }
    }
    assert!(changes > 0);
    failed
}

fn strict_copy_check_predicted_inode(
    current: &crate::ownership::Ownership,
    observed: &crate::ownership::Ownership,
    index: usize,
    predicted: crate::ownership::InodeOwner,
) {
    assert_eq!(observed.inodes.len(), current.inodes.len());
    assert_eq!(observed.inodes[index], predicted);
    assert_eq!(observed.inodes[..index], current.inodes[..index]);
    assert_eq!(observed.inodes[index + 1..], current.inodes[index + 1..]);
}

fn strict_copy_check_committed_ownership(
    fs: &Filesystem,
    context: &MountOperation<'_>,
    dev: &Device,
    predicted: &crate::ownership::Ownership,
    phase: &str,
) {
    let counts = dev.counts();
    let stamp = context.operation.stamp().unwrap();
    let observed = crate::ownership::build_in_operation(
        fs,
        &BlockBuffer::new(fs.sb.block_size()),
        crate::fs::STRICT_COPY_OWNERSHIP_LIMITS,
        &context.operation,
    )
    .unwrap();
    assert_eq!(observed.inodes, predicted.inodes);
    assert_eq!(observed.claims, predicted.claims);
    assert_eq!(observed.tree_records, predicted.tree_records);
    context.operation.check(stamp).unwrap();
    assert_eq!(dev.counts()[1..3], counts[1..3]);
    println!(
        "Strict ownership carried {phase}: epoch={} allocated_inodes={} claims={}",
        context.operation.status().epoch,
        predicted.inodes.len(),
        predicted.claims.len(),
    );
}

/// Predict the single new inode on the verified, initialized linear profile.
fn strict_copy_predict_create_ownership(
    fs: &Filesystem,
    context: &MountOperation<'_>,
    plan: &CreatePlan<'_>,
    current: &crate::ownership::Ownership,
) -> (usize, crate::ownership::InodeOwner) {
    use crate::extent::{ownership::Role as ExtentRole, ExtentHeader};
    use crate::inode_roles::{Role, Storage};
    use crate::ownership::{InodeOwner, Owner};

    let entry = plan.linear_entry.expect("expected an in-place create plan");
    let [group] = fs.groups.as_slice() else {
        panic!("expected one group");
    };
    assert!(!group.flags().contains(bgd::BgdFlags::INODE_UNINIT));
    fs.validate_create_superblock_debit(&plan.buf).unwrap();
    fs.validate_create_inode_allocation(&plan.buf, plan.ino)
        .unwrap();
    fs.validate_linear_create_entries(context, entry.parent, entry.requested, plan)
        .unwrap();

    let (parent_table, parent_offset) =
        bgd::locate_inode(&fs.sb, &fs.groups, entry.parent.ino).unwrap();
    let (child_table, child_offset) = bgd::locate_inode(&fs.sb, &fs.groups, plan.ino).unwrap();
    let (parent, _) = fs
        .buffered_inode_verified(&plan.buf, entry.parent.ino)
        .unwrap();
    let parent_data = fs.linear_create_data_block(&parent).unwrap().unwrap();
    let parent_owner = Owner::Inode {
        ino: entry.parent.ino,
        generation: parent.generation,
        role: Role::Directory,
        storage: ExtentRole::Data {
            logical: 0,
            unwritten: false,
        },
    };
    let claim_index = current
        .claims
        .partition_point(|claim| claim.end <= parent_data);
    let claim = current.claims[claim_index];
    assert_eq!(
        (claim.start, claim.end, claim.owner),
        (parent_data, parent_data + 1, parent_owner)
    );
    let (descriptor, offset) = fs.sb.descriptor_location(0);
    let after_sb = Superblock::parse(plan.buf.dirty[&0][1024..2048].to_vec()).unwrap();
    let after_group =
        BlockGroupDescriptor::parse(&plan.buf.dirty[&descriptor][offset..offset + 64], 64).unwrap();
    assert_eq!(after_sb.free_blocks_count, fs.sb.free_blocks_count);
    assert_eq!(after_group.free_blocks_count, group.free_blocks_count);

    let slots = [
        (parent_table, parent_offset as usize),
        (child_table, child_offset as usize),
    ];
    let inode_size = usize::from(fs.sb.inode_size);
    let mut touched = vec![
        0,
        descriptor,
        group.inode_bitmap,
        parent_table,
        child_table,
        parent_data,
    ];
    touched.sort_unstable();
    touched.dedup();
    assert_eq!(plan.buf.dirty.keys().copied().collect::<Vec<_>>(), touched);
    for table in touched
        .into_iter()
        .filter(|&table| table == parent_table || table == child_table)
    {
        let mut expected = fs.read_block(table).unwrap();
        let staged = &plan.buf.dirty[&table];
        for &(block, offset) in &slots {
            if block == table {
                expected[offset..offset + inode_size]
                    .copy_from_slice(&staged[offset..offset + inode_size]);
            }
        }
        assert_eq!(expected, *staged);
    }

    let (inode, _) = fs.buffered_inode_verified(&plan.buf, plan.ino).unwrap();
    assert!(inode.is_file() && inode.has_extents() && !inode.has_inline_data());
    let root = ExtentHeader::parse(&inode.block).unwrap();
    assert!(root.is_leaf() && root.entries == 0);
    assert_eq!((inode.size, inode.blocks, inode.links_count), (0, 0, 1));
    let index = current
        .inodes
        .binary_search_by_key(&plan.ino, |owner| owner.ino)
        .unwrap_err();
    (
        index,
        InodeOwner {
            ino: plan.ino,
            generation: inode.generation,
            role: Role::Regular,
            storage: Storage::Extents { depth: 0 },
            size: inode.size,
            sectors: inode.blocks,
            links: inode.links_count,
        },
    )
}

/// Predict the one-group sparse write's ownership changes from its dirty
/// metadata and a complete pre-write view. The full scan still gates the test.
fn strict_copy_predict_write_ownership(
    fs: &Filesystem,
    buf: &BlockBuffer,
    current: &crate::ownership::Ownership,
    index: usize,
) -> (
    crate::ownership::InodeOwner,
    Vec<crate::ownership::Claim>,
    [u64; 2],
) {
    use crate::extent::{ownership::Role as ExtentRole, Extent, ExtentHeader, EXT4_EXT_NODE_SIZE};
    use crate::inode_roles::{Role, Storage};
    use crate::ownership::{Claim, InodeOwner, Owner};

    let before = current.inodes[index];
    assert_eq!(before.role, Role::Regular);
    assert_eq!(before.storage, Storage::Extents { depth: 0 });
    assert_eq!((before.size, before.sectors, before.links), (5123, 0, 1));
    let (inode_block, offset) = bgd::locate_inode(&fs.sb, &fs.groups, before.ino).unwrap();
    let table = fs.read_block(inode_block).unwrap();
    let staged_table = &buf.dirty[&inode_block];
    let offset = offset as usize;
    let end = offset + usize::from(fs.sb.inode_size);
    assert_eq!(&staged_table[..offset], &table[..offset]);
    assert_eq!(&staged_table[end..], &table[end..]);
    let old_raw = &table[offset..end];
    let old = Inode::parse(old_raw).unwrap();
    assert!(fs.csum.verify_inode(before.ino, old.generation, old_raw));
    assert!(old.is_file() && old.has_extents() && !old.has_inline_data());
    assert_eq!(old.generation, before.generation);
    assert_eq!(
        (old.size, old.blocks, old.links_count),
        (before.size, before.sectors, before.links)
    );
    let old_root = ExtentHeader::parse(&old.block).unwrap();
    assert!(old_root.is_leaf());
    assert_eq!(old_root.entries, 0);

    let (inode, _) = fs.buffered_inode_verified(buf, before.ino).unwrap();
    assert!(inode.is_file() && inode.has_extents() && !inode.has_inline_data());
    assert_eq!(inode.generation, before.generation);
    assert_eq!(
        (inode.size, inode.blocks, inode.links_count),
        (before.size, 16, before.links)
    );
    let root = ExtentHeader::parse(&inode.block).unwrap();
    assert!(root.is_leaf() && (1..=2).contains(&root.entries));
    let mut claims = Vec::new();
    let mut blocks = Vec::new();
    for i in 1..=usize::from(root.entries) {
        let offset = i * EXT4_EXT_NODE_SIZE;
        let extent = Extent::parse(&inode.block[offset..offset + EXT4_EXT_NODE_SIZE]).unwrap();
        assert!(!extent.uninitialized && (1..=2).contains(&extent.length));
        assert_eq!(extent.logical_block as usize, blocks.len());
        let start = extent.physical_block;
        let end = start + u64::from(extent.length);
        assert!(start > 0 && end <= fs.sb.blocks_count);
        let next = current.claims.partition_point(|claim| claim.end <= start);
        assert!(current
            .claims
            .get(next)
            .is_none_or(|claim| end <= claim.start));
        blocks.extend(start..end);
        claims.push(Claim {
            start,
            end,
            owner: Owner::Inode {
                ino: before.ino,
                generation: before.generation,
                role: Role::Regular,
                storage: ExtentRole::Data {
                    logical: u64::from(extent.logical_block),
                    unwritten: false,
                },
            },
        });
    }
    let [first, second]: [u64; 2] = blocks.try_into().unwrap();
    assert_ne!(first, second);

    let live_sb = fs.read_block(0).unwrap();
    let read_sb = |block: &[u8]| {
        let sb = Superblock::parse(block[1024..2048].to_vec()).unwrap();
        assert!(fs.csum.verify_superblock(&sb.raw));
        sb
    };
    let before_sb = read_sb(&live_sb);
    let after_sb = read_sb(&buf.dirty[&0]);
    assert_eq!(after_sb.free_blocks_count + 2, before_sb.free_blocks_count);
    assert_eq!(after_sb.free_inodes_count, before_sb.free_inodes_count);

    let (descriptor, offset) = fs.sb.descriptor_location(0);
    let live_descriptor = fs.read_block(descriptor).unwrap();
    let read_group = |block: &[u8]| {
        let raw = &block[offset..offset + 64];
        assert!(fs.csum.verify_bgd(0, raw, 64));
        BlockGroupDescriptor::parse(raw, 64).unwrap()
    };
    let before_group = read_group(&live_descriptor);
    let after_group = read_group(&buf.dirty[&descriptor]);
    assert_eq!(
        after_group.free_blocks_count + 2,
        before_group.free_blocks_count
    );
    assert_eq!(
        after_group.free_inodes_count,
        before_group.free_inodes_count
    );
    assert_eq!(after_group.block_bitmap, before_group.block_bitmap);
    let bitmap_block = before_group.block_bitmap;
    let mut bitmap = fs.read_block(bitmap_block).unwrap();
    let coverage = (fs.sb.blocks_per_group as usize).div_ceil(8);
    let checksum = |bitmap: &[u8]| crate::checksum::linux_crc32c(fs.csum.seed, &bitmap[..coverage]);
    assert_eq!(checksum(&bitmap), before_group.block_bitmap_csum);
    for block in [first, second] {
        let bit = (block - u64::from(fs.sb.first_data_block)) as u32;
        assert!(!crate::alloc::bit_is_set(&bitmap, bit));
        bitmap[bit as usize / 8] |= 1 << (bit % 8);
    }
    assert_eq!(buf.dirty[&bitmap_block], bitmap);
    assert_eq!(checksum(&bitmap), after_group.block_bitmap_csum);

    let mut touched = [0, descriptor, bitmap_block, inode_block, first, second];
    touched.sort_unstable();
    assert_eq!(buf.dirty.keys().copied().collect::<Vec<_>>(), touched);
    (
        InodeOwner {
            sectors: inode.blocks,
            ..before
        },
        claims,
        [first, second],
    )
}

fn strict_copy_measure_scan(
    dev: &Device,
    phase: &str,
    build: impl FnOnce() -> Result<crate::ownership::Ownership>,
) -> crate::ownership::Ownership {
    let reads = dev.counts()[0];
    let start = std::time::Instant::now();
    let owners = build().unwrap();
    println!(
        "Strict ownership scan {phase}: allocated_inodes={} charged_reads={} device_reads={} elapsed_us={}",
        owners.inodes.len(),
        owners.charged_reads,
        dev.counts()[0] - reads,
        start.elapsed().as_micros(),
    );
    owners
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

#[derive(Clone, Copy)]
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
