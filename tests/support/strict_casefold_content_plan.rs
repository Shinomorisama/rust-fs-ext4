// Included in a scratch checkout for the verified Linux post-create image.
#[test]
fn strict_casefold_content_plan_is_read_only() {
    use crate::extent::{Extent, ExtentHeader};

    let fixture = std::env::var_os("FS_EXT4_STRICT_CASEFOLD_POST_CREATE")
        .expect("set FS_EXT4_STRICT_CASEFOLD_POST_CREATE to the verified recovered.img");
    let original = std::fs::read(fixture).unwrap();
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
    assert_eq!(fs.sb.block_group_count(), 1);
    assert_eq!(
        fs.sb.casefold_encoding().unwrap(),
        Some(crate::superblock::CasefoldEncoding::Utf8_12_1 { strict: true })
    );
    let parent = fs.lookup_path_bytes(b"/fold_small").unwrap();
    let original_entry = fs.lookup_entry_at(parent, b"Copy-Probe.bin").unwrap();
    let alias = fs.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    let ino = alias.inode;
    assert_eq!((original_entry.inode, ino), (1021, 1021));
    assert_eq!(alias.name, b"Copy-Probe.bin");

    let (inode, raw) = fs.read_inode_verified(ino).unwrap();
    assert!(inode.is_file() && inode.has_extents());
    assert_eq!((inode.size, inode.blocks, inode.links_count), (0, 0, 1));
    let generation = inode.generation;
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
    drop(buf);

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
    dev.writable.store(false, Ordering::SeqCst);
    assert_eq!(fs.read_inode_verified(ino).unwrap().0.size, 0);
    let live = fs.lookup_entry_at(parent, b"copy-probe.bin").unwrap();
    assert_eq!(
        (live.inode, live.name.as_slice()),
        (ino, b"Copy-Probe.bin".as_slice())
    );
    drop(fs);
    assert_eq!(dev.counts()[1..3], [0, 0]);
    assert!(dev.bytes() == original);
    println!("inode={ino} bytes={size} sectors=8 physical={physical} staged_blocks={expected:?} writes=0 flushes=0");
}
