//! Shared operation guard for metadata, namespace and inode resize calls.
//! Writers outside this dispatch need caller exclusion.
use super::*;
use crate::operation::{Health, Operation};
use std::sync::atomic::{AtomicBool, Ordering};

/// Borrowing the mount ties both the guard and device identity to its lifetime.
/// Helpers reuse this context; they never enter the control recursively.
struct MountOperation<'a> {
    fs: &'a Filesystem,
    operation: Operation<'a>,
}

/// Latch before an outer panic catcher can return, even if it keeps the context.
struct EffectFailure<'a> {
    failed: &'a AtomicBool,
    complete: bool,
}

impl Drop for EffectFailure<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.failed.store(true, Ordering::SeqCst);
        }
    }
}

impl MountOperation<'_> {
    fn effect<T>(&mut self, action: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut failure = EffectFailure {
            failed: &self.fs.operation_failed,
            complete: false,
        };
        let result = self.operation.effect(|_| action());
        failure.complete = result.is_ok();
        result
    }

    fn verify_committed<T>(&self, check: impl FnOnce() -> Result<T>) -> Result<T> {
        // A failed readback must prevent a clean release after a durable commit.
        let mut failure = EffectFailure {
            failed: &self.fs.operation_failed,
            complete: false,
        };
        let result = check();
        failure.complete = result.is_ok();
        result
    }
}

impl Drop for MountOperation<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() || self.operation.status().health != Health::Healthy {
            self.fs.operation_failed.store(true, Ordering::SeqCst);
        }
    }
}

/// A callback-backed strict casefold session restricted to the admitted parent.
#[allow(dead_code)] // Exercised by the private copy comparison.
struct StrictCallbackSession<T> {
    // Drop the filesystem before the callback context it borrows.
    fs: Filesystem,
    parent: InodeRef,
    _context: Box<T>,
}

#[allow(dead_code)]
impl<T: Send + Sync> StrictCallbackSession<T> {
    /// The callbacks must accept a pointer to `T`. The context must own
    /// exclusive backing-device access and flush must report durability.
    unsafe fn mount(
        mut context: Box<T>,
        mut cfg: crate::capi::fs_ext4_blockdev_cfg_t,
        parent: &[u8],
    ) -> Result<Self> {
        cfg.context = std::ptr::from_mut(context.as_mut()).cast();
        let dev = unsafe { crate::capi::writable_callback_device(&cfg, true) }
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
        let (fs, parent) = Filesystem::mount_strict_copy_checked(dev, parent)?;
        Ok(Self {
            fs,
            parent,
            _context: context,
        })
    }

    fn create(&self, name: &[u8], mode: u16) -> Result<StrictCopyFile<'_>> {
        self.create_with_attr(name, mode).map(|(file, _)| file)
    }

    fn create_with_attr(&self, name: &[u8], mode: u16) -> Result<(StrictCopyFile<'_>, Inode)> {
        let mut context = self.fs.chmod_operation()?;
        let plan = self.fs.plan_create_at(self.parent, name, mode)?;
        // Require the checked linear validator and refuse staged directory growth.
        if plan.linear_entry.is_none() {
            return Err(Error::Unsupported(
                "strict copy create requires in-place insertion",
            ));
        }
        let (staged, _) = self.fs.buffered_inode_verified(&plan.buf, plan.ino)?;
        let child = InodeRef::new(plan.ino, staged.generation);
        self.fs.commit_create_in(&mut context, plan)?;

        let attr = context.verify_committed(|| self.fs.stat_ino(child))?;
        Ok((
            StrictCopyFile {
                fs: &self.fs,
                identity: child,
            },
            attr,
        ))
    }

    fn flush(&self) -> Result<()> {
        let mut context = self.fs.chmod_operation()?;
        context.effect(|| self.fs.flush())
    }

    fn finish(mut self) -> Result<()> {
        self.flush()?;
        self.fs.finish_after_flush()
    }
}

impl<T> Drop for StrictCallbackSession<T> {
    fn drop(&mut self) {
        // Only explicit finish can release this session cleanly.
        self.fs.operation_failed.store(true, Ordering::SeqCst);
    }
}

/// Owned session for the disposable WinFsp copy probe.
#[cfg(feature = "winfsp-copy-probe")]
pub struct WinFspCopyProbe<T> {
    session: StrictCallbackSession<T>,
    identity: Arc<()>,
    created: Option<InodeRef>,
}

/// File identity bound to a probe session. It can outlive that session.
#[cfg(feature = "winfsp-copy-probe")]
pub struct WinFspProbeFile {
    session: Arc<()>,
    inode: InodeRef,
}

#[cfg(feature = "winfsp-copy-probe")]
impl WinFspProbeFile {
    pub fn inode(&self) -> InodeRef {
        self.inode
    }
}

#[cfg(feature = "winfsp-copy-probe")]
impl<T: Send + Sync> WinFspCopyProbe<T> {
    const DESTINATION: &[u8] = b"Copy-Probe.bin";

    /// Open the fixed probe parent using callbacks backed by the owned context.
    ///
    /// # Safety
    /// The callbacks must accept a pointer to `T` and synchronize access to it.
    /// The context must own exclusive access to the verified disposable regular
    /// image through drop. The flush callback must report durability.
    pub unsafe fn mount(context: Box<T>, cfg: crate::capi::fs_ext4_blockdev_cfg_t) -> Result<Self> {
        Ok(Self {
            session: unsafe { StrictCallbackSession::mount(context, cfg, b"/fold_small") }?,
            identity: Arc::new(()),
            created: None,
        })
    }

    /// Create the one probe destination and return its verified attributes.
    pub fn create(&mut self) -> Result<(WinFspProbeFile, Inode)> {
        if self.created.is_some() {
            return Err(Error::AlreadyExists);
        }
        let (file, attr) = self.session.create_with_attr(Self::DESTINATION, 0o644)?;
        let inode = file.identity;
        self.created = Some(inode);
        Ok((self.file_handle(inode), attr))
    }

    /// Resolve one name in the probe parent and reopen the file created here.
    pub fn reopen(&self, name: &[u8]) -> Result<(WinFspProbeFile, Inode)> {
        let _context = self.session.fs.chmod_operation()?;
        let inode = self.created.ok_or(Error::NotFound)?;
        let entry = self.session.fs.lookup_entry_at(self.session.parent, name)?;
        if entry.name != Self::DESTINATION {
            return Err(Error::NotFound);
        }
        if entry.inode != inode.ino {
            return Err(Error::Stale);
        }
        let attr = self.session.fs.stat_ino(inode)?;
        Ok((self.file_handle(inode), attr))
    }

    fn file_handle(&self, inode: InodeRef) -> WinFspProbeFile {
        WinFspProbeFile {
            session: self.identity.clone(),
            inode,
        }
    }

    /// Read the attributes of the root or the fixed probe parent.
    pub fn stat_directory(&self, path: &[u8]) -> Result<(InodeRef, Inode)> {
        let inode = match path {
            b"/" => InodeRef::any(crate::path::EXT4_ROOT_INODE),
            b"/fold_small" => self.session.parent,
            _ => return Err(Error::NotFound),
        };
        let _context = self.session.fs.chmod_operation()?;
        let attr = self.session.fs.stat_ino(inode)?;
        if !attr.is_dir() {
            return Err(Error::NotADirectory);
        }
        Ok((InodeRef::new(inode.ino, attr.generation), attr))
    }

    /// Read attributes only for a file created by this session.
    pub fn stat(&self, file: &WinFspProbeFile) -> Result<Inode> {
        let bound = self.bound_file(file)?;
        let _context = self.session.fs.chmod_operation()?;
        self.session.fs.stat_ino(bound.identity)
    }

    /// Grow the empty file through its session-bound handle, leaving a hole.
    pub fn resize_empty(&self, file: &WinFspProbeFile, size: u64) -> Result<Inode> {
        let bound = self.bound_file(file)?;
        bound.resize_empty(bound.identity, size)
    }

    /// Fill the reopened sparse file from offset zero and verify its attributes.
    pub fn write_sparse(&self, file: &WinFspProbeFile, data: &[u8]) -> Result<Inode> {
        let bound = self.bound_file(file)?;
        bound.write_sparse(bound.identity, data)
    }

    /// Set the file's modification time and return its verified attributes.
    pub fn set_mtime(&self, file: &WinFspProbeFile, seconds: i64, nanos: u32) -> Result<Inode> {
        let bound = self.bound_file(file)?;
        bound.set_mtime(bound.identity, seconds, nanos)
    }

    fn bound_file(&self, file: &WinFspProbeFile) -> Result<StrictCopyFile<'_>> {
        if !Arc::ptr_eq(&self.identity, &file.session) || self.created != Some(file.inode) {
            return Err(Error::Stale);
        }
        Ok(StrictCopyFile {
            fs: &self.session.fs,
            identity: file.inode,
        })
    }

    /// Flush the checked session without releasing the backing image.
    pub fn flush(&self) -> Result<()> {
        self.session.flush()
    }

    /// Consume the session and release the backing image.
    pub fn finish(self) -> Result<()> {
        self.session.finish()
    }
}

/// The generation-bound file created by this session. Borrowing the mount
/// ties later callbacks to that session and prevents release during their use.
#[allow(dead_code)] // Exercised by the private copy comparison.
struct StrictCopyFile<'a> {
    fs: &'a Filesystem,
    identity: InodeRef,
}

#[allow(dead_code)]
impl StrictCopyFile<'_> {
    fn set_mtime(&self, target: InodeRef, seconds: i64, nanos: u32) -> Result<Inode> {
        let mut context = self.fs.chmod_operation()?;
        if target != self.identity {
            return Err(Error::Stale);
        }
        if nanos >= 1_000_000_000 {
            return Err(Error::InvalidArgument(
                "strict copy requires a precise modification time",
            ));
        }
        let (inode, before) = self.fs.live_inode(target)?;
        if !inode.is_file() {
            return Err(Error::InvalidArgument(
                "strict copy timestamp requires a regular file",
            ));
        }
        let updated = self
            .fs
            .plan_utimens(target, [(0, UTIME_OMIT), (seconds, nanos)])?
            .ok_or(Error::Corrupt("strict copy modification time was omitted"))?;
        let staged = Inode::parse(&updated)?;
        // Changes are confined to ctime, mtime and the split inode checksum.
        if (staged.mtime, staged.mtime_nsec) != (seconds, nanos)
            || before.len() != updated.len()
            || before
                .iter()
                .zip(&updated)
                .enumerate()
                .any(|(offset, (old, new))| {
                    old != new && !matches!(offset, 0x0c..=0x13 | 0x7c..=0x7d | 0x82..=0x8b)
                })
        {
            return Err(Error::Corrupt("strict copy staged modification time"));
        }

        self.fs
            .commit_metadata_in(&mut context, target.ino, &updated)?;
        context.verify_committed(|| {
            let (attr, raw) = self.fs.live_inode(target)?;
            if raw != updated {
                return Err(Error::Corrupt("strict copy modification time readback"));
            }
            Ok(attr)
        })
    }

    fn resize_empty(&self, target: InodeRef, size: u64) -> Result<Inode> {
        let mut context = self.fs.chmod_operation()?;
        if target != self.identity {
            return Err(Error::Stale);
        }
        let (inode, raw) = self.fs.live_inode(target)?;
        if !inode.is_file()
            || !inode.has_extents()
            || inode.has_inline_data()
            || (inode.size, inode.blocks, inode.links_count) != (0, 0, 1)
            || size == 0
        {
            return Err(Error::Unsupported(
                "strict copy resize requires an empty extent file and positive size",
            ));
        }
        if size > self.fs.max_file_size(&inode) {
            return Err(Error::FileTooLarge);
        }

        let raw = self
            .fs
            .build_sparse_grow_inode(target.ino, &inode, raw, size)?;
        self.fs.commit_metadata_in(&mut context, target.ino, &raw)?;
        context.verify_committed(|| {
            let after = self.fs.stat_ino(target)?;
            if (after.size, after.blocks, after.links_count) != (size, 0, 1)
                || after.block != inode.block
            {
                return Err(Error::Corrupt("strict copy resize readback"));
            }
            Ok(after)
        })
    }

    /// Fill both blocks of the sparse file in a single checked transaction.
    fn write_sparse(&self, target: InodeRef, data: &[u8]) -> Result<Inode> {
        let mut context = self.fs.chmod_operation()?;
        if target != self.identity {
            return Err(Error::Stale);
        }
        let (inode, raw) = self.fs.live_inode(target)?;
        let bs = self.fs.sb.block_size() as usize;
        let root = crate::extent::ExtentHeader::parse(&inode.block)?;
        if !inode.is_file()
            || !inode.has_extents()
            || inode.has_inline_data()
            || !root.is_leaf()
            || root.entries != 0
            || (inode.size, inode.blocks, inode.links_count) != (data.len() as u64, 0, 1)
            || !(bs + 1..=2 * bs).contains(&data.len())
            || self.fs.pwrite_chunk_blocks() < 2
        {
            return Err(Error::Unsupported(
                "strict copy write requires a two-block sparse file",
            ));
        }

        let (buf, size) =
            self.fs
                .stage_pwrite_chunk(target.ino, inode, raw, 0, data.len() as u64, data)?;
        if size != data.len() as u64 {
            return Err(Error::Corrupt("strict copy staged write size"));
        }
        self.verify_sparse_write(&buf, target, data)?;
        self.fs.commit_guarded_buffer(&mut context, buf)?;
        context.verify_committed(|| {
            let after = self.fs.stat_ino(target)?;
            let mut bytes = vec![0; data.len()];
            if (after.size, after.blocks, after.links_count) != (size, (2 * bs / 512) as u64, 1)
                || self.fs.read_ino(target, 0, &mut bytes)? != data.len()
                || bytes != data
            {
                return Err(Error::Corrupt("strict copy write readback"));
            }
            Ok(after)
        })
    }

    fn verify_sparse_write(&self, buf: &BlockBuffer, target: InodeRef, data: &[u8]) -> Result<()> {
        use crate::extent::{Extent, ExtentHeader, EXT4_EXT_NODE_SIZE};

        let fs = self.fs;
        let bs = fs.sb.block_size() as usize;
        let bad_plan = || Error::Corrupt("strict copy staged write");
        let (staged, _) = fs.buffered_inode_verified(buf, target.ino)?;
        let root = ExtentHeader::parse(&staged.block)?;
        if !staged.is_file()
            || !staged.has_extents()
            || staged.has_inline_data()
            || target.generation != Some(staged.generation)
            || (staged.size, staged.blocks, staged.links_count)
                != (data.len() as u64, (2 * bs / 512) as u64, 1)
            || !root.is_leaf()
            || !(1..=2).contains(&root.entries)
        {
            return Err(bad_plan());
        }
        let mut blocks = Vec::with_capacity(2);
        for bytes in staged
            .block
            .chunks_exact(EXT4_EXT_NODE_SIZE)
            .skip(1)
            .take(usize::from(root.entries))
        {
            let extent = Extent::parse(bytes)?;
            if extent.uninitialized
                || extent.logical_block as usize != blocks.len()
                || !(1..=2).contains(&extent.length)
                || blocks.len() + usize::from(extent.length) > 2
            {
                return Err(bad_plan());
            }
            blocks.extend(extent.physical_block..extent.physical_block + u64::from(extent.length));
        }
        let [first, second]: [u64; 2] = blocks.try_into().map_err(|_| bad_plan())?;
        if first == second {
            return Err(bad_plan());
        }
        fs.casefold_check_allocation(buf, [first, second])?;

        // The private mount proved ownership from a clean bitmap, and create
        // and sparse resize could not allocate data. Account for this write
        // by checking the exact bitmap, counters and set of staged blocks.
        let mut expected = BlockBuffer::new(fs.sb.block_size());
        let group = fs.casefold_current_descriptor(&expected, 0, fs.sb.blocks_count)?;
        let sb = Superblock::parse(fs.read_block(0)?[1024..2048].to_vec())?;
        let bitmap = fs.read_block(group.block_bitmap)?;
        let coverage = (fs.sb.blocks_per_group as usize).div_ceil(8);
        let bits = bitmap.get(..coverage).ok_or_else(bad_plan)?;
        if group.flags().contains(bgd::BgdFlags::BLOCK_UNINIT)
            || group.free_blocks_count < 2
            || sb.free_blocks_count != u64::from(group.free_blocks_count)
            || !fs.csum.verify_superblock(&sb.raw)
            || crate::checksum::linux_crc32c(fs.csum.seed, bits) != group.block_bitmap_csum
        {
            return Err(bad_plan());
        }
        for block in [first, second] {
            let bit = (block - u64::from(fs.sb.first_data_block)) as u32;
            if crate::alloc::bit_is_set(bits, bit) {
                return Err(bad_plan());
            }
            fs.buffer_mark_block_run_used(&mut expected, block, 1)?;
        }
        fs.buffer_patch_bgd_counters(&mut expected, 0, -2, 0, 0)?;
        fs.buffer_patch_sb_counters(&mut expected, -2, 0)?;

        let (table, offset) = bgd::locate_inode(&fs.sb, &fs.groups, target.ino)?;
        let staged_table = buf
            .dirty
            .get(&table)
            .filter(|bytes| bytes.len() == bs)
            .ok_or_else(bad_plan)?;
        let live_table = fs.read_block(table)?;
        let offset = offset as usize;
        let end = offset + usize::from(fs.sb.inode_size);
        let mut tail = vec![0; bs];
        tail[..data.len() - bs].copy_from_slice(&data[bs..]);
        if staged_table[..offset] != live_table[..offset]
            || staged_table[end..] != live_table[end..]
            || buf.dirty.get(&first).map(Vec::as_slice) != Some(&data[..bs])
            || buf.dirty.get(&second) != Some(&tail)
            || buf.dirty.len() != expected.dirty.len() + 3
            || expected
                .dirty
                .iter()
                .any(|(block, bytes)| buf.dirty.get(block) != Some(bytes))
        {
            return Err(bad_plan());
        }
        Ok(())
    }
}

impl Filesystem {
    pub(super) fn guarded_link_bytes(&self, src: &[u8], dst: &[u8]) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.link_bytes_in(&mut context, src, dst).map(|_| ())
    }

    pub(super) fn guarded_link_from(
        &self,
        target: impl Into<InodeRef>,
        dir: impl Into<InodeRef>,
        name: &[u8],
    ) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.link_from_in(&mut context, target, dir, name)
            .map(|_| ())
    }

    /// Optional C attrs describe the existing target, under the same context.
    /// A read error may follow one committed alias and does not undo that link.
    pub(crate) fn guarded_link_with_attr(
        &self,
        target: InodeRef,
        dir: InodeRef,
        name: &[u8],
        read_attr: bool,
    ) -> Result<(u32, Option<Inode>)> {
        let mut context = self.chmod_operation()?;
        let ino = self.link_from_in(&mut context, target, dir, name)?;
        let attr = if read_attr {
            Some(self.stat_ino(ino)?)
        } else {
            None
        };
        Ok((ino, attr))
    }

    fn link_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        src: &[u8],
        dst: &[u8],
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let (parent_path, name) = split_parent_and_base(dst)?;
        if name.len() > 255 {
            return Err(Error::NameTooLong);
        }
        let target = self.resolve(src)?;
        // Keep the path source-directory refusal before destination walking.
        if self.live_inode(target.into())?.0.is_dir() {
            return Err(Error::IsADirectory);
        }
        let parent = self.resolve_dir(parent_path)?;
        self.link_from_in(context, target, parent, name)
    }

    fn link_from_in(
        &self,
        context: &mut MountOperation<'_>,
        target: impl Into<InodeRef>,
        dir: impl Into<InodeRef>,
        name: &[u8],
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.write_refusal()?; // Retain the second path volume verdict.
        let plan = self.plan_link_at(target, dir, name)?;
        self.commit_link_in(context, plan)
    }

    /// Link-only trusted whole-plan boundary; no generic ownership seal.
    fn commit_link_in(&self, context: &mut MountOperation<'_>, mut plan: LinkPlan) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.prepare_optional_dirty_superblock(&mut plan.buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        let target = plan.target;
        // Publication can run even for allocation-free plans with no overrides.
        context.effect(|| self.commit_block_buffer(plan.buf))?;
        Ok(target)
    }

    fn prepare_optional_dirty_superblock(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        // Operations without allocation changes can omit the primary superblock.
        let Some(block) = buf.dirty.get_mut(&(offset / bs)) else {
            return Ok(());
        };
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn guarded_create_bytes(&self, path: &[u8], mode: u16) -> Result<u32> {
        let mut context = self.chmod_operation()?;
        self.create_bytes_in(&mut context, path, mode)
    }

    pub(super) fn guarded_create_from(
        &self,
        dir: impl Into<InodeRef>,
        name: &[u8],
        mode: u16,
    ) -> Result<u32> {
        let mut context = self.chmod_operation()?;
        self.create_from_in(&mut context, dir, name, mode)
    }

    /// The optional C readback is still part of the same excluded operation.
    /// Its read error can follow a successful creation and does not undo it.
    pub(crate) fn guarded_create_with_attr(
        &self,
        dir: InodeRef,
        name: &[u8],
        mode: u16,
        read_attr: bool,
    ) -> Result<(u32, Option<Inode>)> {
        let mut context = self.chmod_operation()?;
        let ino = self.create_from_in(&mut context, dir, name, mode)?;
        let attr = if read_attr {
            Some(self.stat_ino(ino)?)
        } else {
            None
        };
        Ok((ino, attr))
    }

    fn create_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        mode: u16,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        // Linux's measured regular/missing parent errors precede final-name
        // length. Keep resolve_new_parent unchanged for other creation families.
        let (parent, name) = self.resolve_parent(path)?;
        self.create_path_in(context, parent, name, mode)
    }

    fn create_path_in(
        &self,
        context: &mut MountOperation<'_>,
        parent: u32,
        name: &[u8],
        mode: u16,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        // Path parent type precedes final length; counted-name calls retain
        // their earlier name validation and arbitrary-conversion priorities.
        self.live_dir(parent.into())?;
        check_new_entry_name(name)?;
        let plan = self.plan_create_at(parent.into(), name, mode)?;
        self.commit_create_in(context, plan)
    }

    fn create_from_in(
        &self,
        context: &mut MountOperation<'_>,
        dir: impl Into<InodeRef>,
        name: &[u8],
        mode: u16,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        // Retain the second path verdict and create's Into-before-name contract.
        self.write_refusal()?;
        let dir = dir.into();
        let plan = self.plan_create_at(dir, name, mode)?;
        self.commit_create_in(context, plan)
    }

    /// Create-only trusted staging, including the full allocation publication.
    fn commit_create_in(
        &self,
        context: &mut MountOperation<'_>,
        mut plan: CreatePlan<'_>,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        if let Some(entry) = plan.linear_entry {
            self.validate_create_superblock_debit(&plan.buf)?;
            self.validate_linear_create_entries(context, entry.parent, entry.requested, &plan)?;
            let (table_block, _) = bgd::locate_inode(&self.sb, &self.groups, plan.ino)?;
            if !plan.buf.dirty.contains_key(&table_block) {
                return Err(Error::Corrupt("staged create child inode is missing"));
            }
            let (child, _) = self.buffered_inode_verified(&plan.buf, plan.ino)?;
            if !child.is_file() || child.size != 0 || child.blocks != 0 || child.links_count != 1 {
                return Err(Error::Corrupt(
                    "staged create child must be an empty regular file with one link",
                ));
            }
            // The verified inode lookup bounds the child number and its group.
            self.validate_create_inode_allocation(&plan.buf, plan.ino)?;
        }
        self.prepare_create_buffer(&mut plan.buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        context.effect(|| self.commit_block_buffer(plan.buf))?;
        Ok(plan.ino)
    }

    fn validate_create_inode_allocation(&self, buf: &BlockBuffer, ino: u32) -> Result<()> {
        let ipg = self.sb.inodes_per_group;
        let index = ino - 1;
        let group = index / ipg;
        let bit = index % ipg;
        let block = self.groups[group as usize].inode_bitmap;
        let staged = buf
            .dirty
            .get(&block)
            .filter(|bytes| bytes.len() == self.sb.block_size() as usize)
            .ok_or(Error::Corrupt("staged create inode bitmap shape"))?;
        if !crate::alloc::bit_is_set(staged, bit) {
            return Err(Error::Corrupt("staged create child inode is unallocated"));
        }
        let (current, prepared) = self.validate_create_group_debit(buf, group)?;
        let coverage = (ipg as usize).div_ceil(8);
        let checksum_bytes = staged.get(..coverage).ok_or(Error::Corrupt(
            "staged create inode bitmap checksum coverage",
        ))?;
        // The checked create profile requires 64-byte descriptors.
        if crate::checksum::linux_crc32c(self.csum.seed, checksum_bytes)
            != prepared.inode_bitmap_csum
        {
            return Err(Error::BadChecksum {
                what: "inode bitmap",
            });
        }
        // INODE_UNINIT licenses the planner to construct the bitmap from scratch.
        if !current.flags().contains(bgd::BgdFlags::INODE_UNINIT) {
            let mut expected = self.read_block(block)?;
            if crate::checksum::linux_crc32c(self.csum.seed, &expected[..coverage])
                != current.inode_bitmap_csum
            {
                return Err(Error::BadChecksum {
                    what: "current inode bitmap",
                });
            }
            if crate::alloc::bit_is_set(&expected, bit) {
                return Err(Error::Corrupt("create child inode is already allocated"));
            }
            expected[(bit / 8) as usize] |= 1 << (bit % 8);
            if expected.as_slice() != staged.as_slice() {
                return Err(Error::Corrupt(
                    "staged create inode bitmap changes other bits",
                ));
            }
        }
        Ok(())
    }

    fn validate_create_group_debit(
        &self,
        buf: &BlockBuffer,
        group: u32,
    ) -> Result<(BlockGroupDescriptor, BlockGroupDescriptor)> {
        let (block, offset) = self.sb.descriptor_location(u64::from(group));
        let staged = buf
            .dirty
            .get(&block)
            .filter(|bytes| bytes.len() == self.sb.block_size() as usize)
            .ok_or(Error::Corrupt("staged create group descriptor block shape"))?;
        let desc_size = self.sb.desc_size;
        let descriptor = |bytes: &[u8]| {
            let raw = bytes
                .get(offset..offset + usize::from(desc_size))
                .ok_or(Error::Corrupt("create group descriptor outside block"))?;
            if !self.csum.verify_bgd(group, raw, desc_size) {
                return Err(Error::BadChecksum {
                    what: "block group descriptor",
                });
            }
            BlockGroupDescriptor::parse(raw, desc_size)
        };
        let current = descriptor(&self.read_block(block)?)?;
        let staged = descriptor(staged)?;
        if current.free_inodes_count.checked_sub(1) != Some(staged.free_inodes_count) {
            return Err(Error::Corrupt("staged create group inode debit"));
        }
        Ok((current, staged))
    }

    /// Verify the staged checksum before commit preparation updates it.
    fn validate_create_superblock_debit(&self, buf: &BlockBuffer) -> Result<()> {
        use crate::superblock::{SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE};

        let bs = u64::from(self.sb.block_size());
        let block = SUPERBLOCK_OFFSET / bs;
        let start = (SUPERBLOCK_OFFSET % bs) as usize;
        let staged = buf
            .dirty
            .get(&block)
            .filter(|bytes| bytes.len() == bs as usize)
            .ok_or(Error::Corrupt("staged create superblock shape"))?;
        let free_inodes = |bytes: &[u8]| {
            let raw = bytes
                .get(start..start + SUPERBLOCK_SIZE)
                .ok_or(Error::Corrupt("create superblock outside block"))?;
            if !self.csum.verify_superblock(raw) {
                return Err(Error::BadChecksum { what: "superblock" });
            }
            Ok(Superblock::parse(raw.to_vec())?.free_inodes_count)
        };
        let current = free_inodes(&self.read_block(block)?)?;
        let staged = free_inodes(staged)?;
        if current.checked_sub(1) != Some(staged) {
            return Err(Error::Corrupt("staged create superblock inode debit"));
        }
        Ok(())
    }

    fn prepare_create_buffer(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        // Every create allocates an inode and must carry primary SB debits.
        let block = buf
            .dirty
            .get_mut(&(offset / bs))
            .ok_or(Error::Corrupt("create prepared superblock missing"))?;
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("create prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("create prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    fn validate_linear_create_entries(
        &self,
        context: &MountOperation<'_>,
        parent: InodeRef,
        requested: &[u8],
        plan: &CreatePlan<'_>,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        let generation = parent.generation.ok_or(Error::Stale)?;
        let (before, _) = self.live_dir(parent)?;
        let block = self
            .linear_create_data_block(&before)?
            .ok_or(Error::Unsupported("staged create directory profile"))?;
        let (after, _) = self.buffered_inode_verified(&plan.buf, parent.ino)?;
        if !after.is_dir()
            || after.generation != generation
            || after.size != before.size
            || after.block != before.block
            || after.flags != before.flags
            || after.blocks != before.blocks
            || after.links_count != before.links_count
        {
            return Err(Error::CorruptDirEntry(
                "staged create changed parent identity or storage",
            ));
        }
        let staged = plan
            .buf
            .dirty
            .get(&block)
            .filter(|bytes| bytes.len() == self.sb.block_size() as usize)
            .ok_or(Error::CorruptDirEntry(
                "staged create directory block is absent or short",
            ))?;
        let read_entries = |bytes: &[u8]| {
            if !crate::dir::has_csum_tail(bytes) {
                return Err(Error::BadChecksum {
                    what: "directory block",
                });
            }
            crate::dir::parse_block_verified(bytes, true, parent.ino, generation, &self.csum)
        };
        let base = read_entries(&self.read_block(block)?)?;
        let mut prepared = read_entries(staged)?;
        const MISMATCH: Error =
            Error::CorruptDirEntry("staged create entries differ from its request");
        let encoding = before.directory_casefold_encoding(&self.sb)?;
        let lookup_name = crate::casefold::LookupName::new(requested, encoding)?;
        for entry in &base {
            if lookup_name.matches(&entry.name)? || entry.inode == plan.ino {
                return Err(MISMATCH);
            }
        }
        let added = prepared
            .iter()
            .position(|entry| {
                entry.name == requested
                    && entry.inode == plan.ino
                    && entry.file_type == crate::dir::DirEntryType::RegFile
            })
            .ok_or(MISMATCH)?;
        prepared.remove(added);
        if !base
            .iter()
            .map(|e| (e.inode, e.name.as_slice(), e.file_type))
            .eq(prepared
                .iter()
                .map(|e| (e.inode, e.name.as_slice(), e.file_type)))
        {
            return Err(MISMATCH);
        }
        Ok(())
    }

    pub(super) fn guarded_mkdir_bytes(&self, path: &[u8], mode: u16) -> Result<u32> {
        let mut context = self.chmod_operation()?;
        self.mkdir_bytes_in(&mut context, path, mode)
    }

    pub(super) fn guarded_mkdir_from(
        &self,
        dir: impl Into<InodeRef>,
        name: &[u8],
        mode: u16,
    ) -> Result<u32> {
        let mut context = self.chmod_operation()?;
        self.mkdir_from_in(&mut context, dir, name, mode)
    }

    /// The optional C readback is still part of the same excluded operation.
    /// Its read error can follow a successful creation and does not undo it.
    pub(crate) fn guarded_mkdir_with_attr(
        &self,
        dir: InodeRef,
        name: &[u8],
        mode: u16,
        read_attr: bool,
    ) -> Result<(u32, Option<Inode>)> {
        let mut context = self.chmod_operation()?;
        let ino = self.mkdir_from_in(&mut context, dir, name, mode)?;
        let attr = if read_attr {
            Some(self.stat_ino(ino)?)
        } else {
            None
        };
        Ok((ino, attr))
    }

    fn mkdir_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        mode: u16,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        // Linux's measured regular/missing parent errors precede final-name
        // length. Keep resolve_new_parent unchanged for other creation families.
        let (parent, name) = self.resolve_parent(path)?;
        self.mkdir_path_in(context, parent, name, mode)
    }

    fn mkdir_path_in(
        &self,
        context: &mut MountOperation<'_>,
        parent: u32,
        name: &[u8],
        mode: u16,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        // Path parent type precedes final length; counted-name calls retain
        // their earlier name validation and arbitrary-conversion priorities.
        self.live_dir(parent.into())?;
        check_new_entry_name(name)?;
        let plan = self.plan_mkdir_at(parent.into(), name, mode)?;
        self.commit_mkdir_in(context, plan)
    }

    fn mkdir_from_in(
        &self,
        context: &mut MountOperation<'_>,
        dir: impl Into<InodeRef>,
        name: &[u8],
        mode: u16,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        // Retain the second path verdict and counted-name-before-Into contract.
        self.write_refusal()?;
        check_new_entry_name(name)?;
        let plan = self.plan_mkdir_at(dir.into(), name, mode)?;
        self.commit_mkdir_in(context, plan)
    }

    /// Mkdir-only trusted staging, including the full allocation publication.
    fn commit_mkdir_in(
        &self,
        context: &mut MountOperation<'_>,
        mut plan: MkdirPlan,
    ) -> Result<u32> {
        self.check_chmod_context(context)?;
        self.prepare_mkdir_buffer(&mut plan.buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        context.effect(|| self.commit_block_buffer(plan.buf))?;
        Ok(plan.ino)
    }

    fn prepare_mkdir_buffer(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        // Every mkdir allocates an inode and must carry primary SB debits.
        let block = buf
            .dirty
            .get_mut(&(offset / bs))
            .ok_or(Error::Corrupt("mkdir prepared superblock missing"))?;
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("mkdir prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("mkdir prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn guarded_rmdir_bytes(&self, path: &[u8]) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.rmdir_bytes_in(&mut context, path)
    }

    pub(super) fn guarded_rmdir_from(&self, dir: impl Into<InodeRef>, name: &[u8]) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.rmdir_from_in(&mut context, dir, name)
    }

    fn rmdir_bytes_in(&self, context: &mut MountOperation<'_>, path: &[u8]) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let (parent, name) = self.resolve_parent(path)?;
        self.rmdir_path_in(context, parent, name)
    }

    fn rmdir_path_in(
        &self,
        context: &mut MountOperation<'_>,
        parent: u32,
        name: &[u8],
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        // Preserve the nested volume verdict before resolved-parent policy.
        self.write_refusal()?;
        self.live_dir(parent.into())?;
        check_rmdir_name(name)?;
        let buf = self.plan_rmdir_at(parent.into(), name)?;
        self.commit_rmdir_in(context, buf)
    }

    fn rmdir_from_in(
        &self,
        context: &mut MountOperation<'_>,
        dir: impl Into<InodeRef>,
        name: &[u8],
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?; // Verdict before names and arbitrary conversion.
        check_rmdir_name(name)?;
        let buf = self.plan_rmdir_at(dir.into(), name)?;
        self.commit_rmdir_in(context, buf)
    }

    /// Rmdir-only trusted-plan boundary; preserve every staged credit and byte.
    fn commit_rmdir_in(
        &self,
        context: &mut MountOperation<'_>,
        mut buf: BlockBuffer,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.prepare_rmdir_buffer(&mut buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        // Includes journal checkpoint/direct flush and allocation publication.
        context.effect(|| self.commit_block_buffer(buf))
    }

    fn prepare_rmdir_buffer(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        // Even inline rmdir releases an inode and must carry primary SB credits.
        let block = buf
            .dirty
            .get_mut(&(offset / bs))
            .ok_or(Error::Corrupt("rmdir prepared superblock missing"))?;
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("rmdir prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("rmdir prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn guarded_unlink_bytes(&self, path: &[u8]) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.unlink_bytes_in(&mut context, path)
    }

    pub(super) fn guarded_unlink_from(&self, dir: impl Into<InodeRef>, name: &[u8]) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.unlink_from_in(&mut context, dir, name)
    }

    fn unlink_bytes_in(&self, context: &mut MountOperation<'_>, path: &[u8]) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let trailing_slash = path.len() > 1 && path.ends_with(b"/");
        let (parent_path, base_name) = split_parent_and_base(path)?;
        let parent_ino = self.resolve_dir(parent_path)?;
        if trailing_slash {
            let (parent_inode, _) = self.live_dir(parent_ino.into())?;
            let target_ino = self.find_entry_in_dir(parent_ino, &parent_inode, base_name)?;
            let (target_inode, _) = self.live_inode(target_ino.into())?;
            return Err(if target_inode.is_dir() {
                Error::IsADirectory
            } else {
                Error::NotADirectory
            });
        }
        self.unlink_from_in(context, parent_ino, base_name)
    }

    fn unlink_from_in(
        &self,
        context: &mut MountOperation<'_>,
        dir: impl Into<InodeRef>,
        name: &[u8],
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        check_entry_name(name)?;
        let buf = self.plan_unlink_at(dir.into(), name)?;
        self.commit_unlink_in(context, buf)
    }

    /// Unlink-only boundary: retain the planner's credits and all other bytes.
    fn commit_unlink_in(
        &self,
        context: &mut MountOperation<'_>,
        mut buf: BlockBuffer,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.prepare_unlink_buffer(&mut buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        context.effect(|| self.commit_block_buffer(buf))
    }

    fn prepare_unlink_buffer(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        let Some(block) = buf.dirty.get_mut(&(offset / bs)) else {
            return Ok(());
        };
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("unlink prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("unlink prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    fn chmod_operation(&self) -> Result<MountOperation<'_>> {
        if self.operation_failed.load(Ordering::SeqCst) {
            return Err(Error::ReadOnly);
        }
        match self.try_enter_operation() {
            Ok(operation) => Ok(MountOperation {
                fs: self,
                operation,
            }),
            Err(error) => {
                // Contention is an untouched refusal, not a mount failure.
                if matches!(error, Error::Corrupt(_)) {
                    self.operation_failed.store(true, Ordering::SeqCst);
                }
                Err(error)
            }
        }
    }

    fn check_chmod_context(&self, context: &MountOperation<'_>) -> Result<()> {
        // Identity precedes even device property callbacks.
        if !std::ptr::eq(self, context.fs) {
            return Err(Error::Stale);
        }
        if self.operation_failed.load(Ordering::SeqCst) {
            return Err(Error::ReadOnly);
        }
        context.operation.stamp()?;
        Ok(())
    }

    pub(crate) fn guarded_chmod_bytes(&self, path: &[u8], mode: u16) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.chmod_bytes_in(&mut context, path, mode)
    }

    #[allow(dead_code)] // Retained as a direct private-adapter control.
    pub(crate) fn guarded_chmod_ino(&self, r: InodeRef, mode: u16) -> Result<()> {
        self.guarded_chmod_from(r, mode)
    }

    pub(super) fn guarded_chmod_from(&self, r: impl Into<InodeRef>, mode: u16) -> Result<()> {
        let mut context = self.chmod_operation()?;
        // Into can run arbitrary caller code. Entry and verdict must precede it;
        // conversion is planning, before any marker/effect is attempted.
        self.write_refusal()?;
        self.chmod_ino_in(&mut context, r.into(), mode)
    }

    fn chmod_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        mode: u16,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?; // verdict only; refuse_write would write a marker
        let ino = self.resolve(path)?;
        self.chmod_ino_in(context, ino.into(), mode)
    }

    fn chmod_ino_in(&self, context: &mut MountOperation<'_>, r: InodeRef, mode: u16) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let raw = self.plan_chmod(r, mode)?;
        self.commit_metadata_in(context, r.ino, &raw)
    }

    pub(super) fn guarded_chown_bytes(&self, path: &[u8], uid: u32, gid: u32) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.chown_bytes_in(&mut context, path, uid, gid)
    }

    pub(super) fn guarded_chown_from(
        &self,
        r: impl Into<InodeRef>,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.write_refusal()?;
        self.chown_ino_in(&mut context, r.into(), uid, gid)
    }

    fn chown_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let ino = self.resolve(path)?;
        self.chown_ino_in(context, ino.into(), uid, gid)
    }

    fn chown_ino_in(
        &self,
        context: &mut MountOperation<'_>,
        r: InodeRef,
        uid: u32,
        gid: u32,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let raw = self.plan_chown(r, uid, gid)?;
        self.commit_metadata_in(context, r.ino, &raw)
    }

    fn commit_metadata_in(
        &self,
        context: &mut MountOperation<'_>,
        ino: u32,
        raw: &[u8],
    ) -> Result<()> {
        let mut buf = BlockBuffer::new(self.sb.block_size());
        self.buffer_write_inode(&mut buf, ino, raw)?;
        self.commit_guarded_buffer(context, buf)
    }

    fn commit_guarded_buffer(
        &self,
        context: &mut MountOperation<'_>,
        mut buf: BlockBuffer,
    ) -> Result<()> {
        // A buffer staged before the first write can contain a clean superblock.
        // Its checkpoint must preserve the live dirty marker.
        self.prepare_optional_dirty_superblock(&mut buf)?;
        // Planning refusals above have no uncertain-write effect. Both actual
        // mutation phases include all callbacks, flushes and completion checks.
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        context.effect(|| self.commit_block_buffer(buf))
    }

    pub(super) fn guarded_pwrite_bytes(
        &self,
        path: &[u8],
        offset: u64,
        data: &[u8],
    ) -> Result<u64> {
        let mut context = self.chmod_operation()?;
        self.write_refusal()?;
        let target = self.resolve(path)?;
        self.pwrite_ino_in(&mut context, target.into(), offset, data)
    }

    pub(super) fn guarded_pwrite_from(
        &self,
        target: impl Into<InodeRef>,
        offset: u64,
        data: &[u8],
    ) -> Result<u64> {
        let mut context = self.chmod_operation()?;
        self.write_refusal()?;
        self.pwrite_ino_in(&mut context, target.into(), offset, data)
    }

    fn pwrite_ino_in(
        &self,
        context: &mut MountOperation<'_>,
        r: InodeRef,
        offset: u64,
        data: &[u8],
    ) -> Result<u64> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let ino = r.ino;
        let (inode, raw) = self.live_inode(r)?;
        if !inode.is_file() {
            return Err(Error::InvalidArgument(
                "pwrite target is not a regular file",
            ));
        }
        if !inode.has_extents() && !inode.has_inline_data() {
            return Err(Error::InvalidArgument(
                "pwrite: legacy (non-extents) inodes not supported in v1",
            ));
        }

        if data.is_empty() {
            // No-op (no size change either — a zero-length pwrite at any
            // offset is a no-op per POSIX `pwrite(2)`).
            return Ok(inode.size);
        }

        let bs = self.sb.block_size() as u64;
        let len = data.len() as u64;
        let end = offset
            .checked_add(len)
            .ok_or(Error::InvalidArgument("pwrite: offset+len overflow"))?;

        // A pwrite journals its data blocks and its metadata in ONE
        // transaction, and a transaction has to fit in the journal: the
        // writer checkpoints every commit, so the whole log is free for each
        // one, and it refuses a transaction longer than that. A write larger
        // than the chunk the journal can take is cut into block-aligned
        // chunks, each its own transaction and each atomic (POSIX pwrite is
        // not atomic across a large range anyway). A transaction carries as
        // many descriptor blocks as it needs (#147), so descriptor capacity
        // is not the bound; it only counts toward the journal's length (#293).
        let max_data_blocks = self.pwrite_chunk_blocks();
        let max_chunk = max_data_blocks * bs;
        if len > max_chunk {
            let mut chunk_off = 0u64;
            while chunk_off < len {
                let take = max_chunk.min(len - chunk_off);
                let s = chunk_off as usize;
                let e = (chunk_off + take) as usize;
                self.pwrite_ino_in(context, r, offset + chunk_off, &data[s..e])?;
                chunk_off += take;
            }
            let (after, _) = self.read_inode_verified(ino)?;
            return Ok(after.size);
        }

        let (buf, new_size) = self.stage_pwrite_chunk(ino, inode, raw, offset, end, data)?;
        self.commit_guarded_buffer(context, buf)?;
        Ok(new_size)
    }

    pub(super) fn guarded_truncate_from(
        &self,
        target: impl Into<InodeRef>,
        new_size: u64,
    ) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.write_refusal()?;
        let target = target.into();
        let (inode, raw) = self.live_inode(target)?;
        if inode.is_dir() {
            return Err(Error::IsADirectory);
        }
        if !inode.is_file() {
            return Err(Error::InvalidArgument(
                "truncate target is not a regular file",
            ));
        }
        if new_size < inode.size {
            return self.apply_truncate_shrink(target.ino, new_size);
        }
        if inode.has_inline_data() {
            return self.apply_truncate_grow(target.ino, new_size);
        }
        if new_size > self.max_file_size(&inode) {
            return Err(Error::FileTooLarge);
        }
        // Equality follows the grow path so it still updates the timestamps.
        let raw = self.build_sparse_grow_inode(target.ino, &inode, raw, new_size)?;
        self.commit_metadata_in(&mut context, target.ino, &raw)
    }

    pub(super) fn guarded_setxattr_bytes(
        &self,
        path: &[u8],
        name: &str,
        value: &[u8],
    ) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.setxattr_bytes_in(&mut context, path, name, value)
    }

    fn setxattr_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        name: &str,
        value: &[u8],
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let Some(buf) = self.plan_setxattr(path, name, value)? else {
            return Ok(());
        };
        self.commit_setxattr_in(context, buf)
    }

    /// Setter-only whole-plan boundary. This is not admission or a sealed plan.
    fn commit_setxattr_in(
        &self,
        context: &mut MountOperation<'_>,
        mut buf: BlockBuffer,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.prepare_setxattr_buffer(&mut buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        // Includes journal checkpoint, flush and allocation-view publication.
        context.effect(|| self.commit_block_buffer(buf))
    }

    /// The planner may have read the primary superblock while still clean.
    /// Normalize that owned image, preserving its planned counters and all
    /// unrelated bytes. Never replace it with a fresh disk or mount snapshot.
    fn prepare_setxattr_buffer(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        let Some(block) = buf.dirty.get_mut(&(offset / bs)) else {
            return Ok(()); // Inode-only plans need no superblock write.
        };
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("setxattr prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("setxattr prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn guarded_removexattr_bytes(&self, path: &[u8], name: &str) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.removexattr_bytes_in(&mut context, path, name)
    }

    fn removexattr_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        name: &str,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        let buf = self.plan_removexattr(path, name)?;
        self.commit_removexattr_in(context, buf)
    }

    /// Only the removal planner calls this whole-buffer boundary. This is not
    /// transaction admission, a sealed plan, or a change to raw commit semantics.
    fn commit_removexattr_in(
        &self,
        context: &mut MountOperation<'_>,
        mut buf: BlockBuffer,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.prepare_removexattr_buffer(&mut buf)?;
        if !self.marked_not_clean.load(Ordering::SeqCst) {
            context.effect(|| self.mark_not_clean_once())?;
        }
        // Include checkpoint/flush and post-durability allocation publication;
        // even a publication unwind must retire later writes and clean close.
        context.effect(|| self.commit_block_buffer(buf))
    }

    /// The planner may have read the primary superblock while still clean.
    /// Normalize that owned image, preserving its planned counters and all
    /// unrelated bytes. Never replace it with a fresh disk or mount snapshot.
    fn prepare_removexattr_buffer(&self, buf: &mut BlockBuffer) -> Result<()> {
        let bs = u64::from(self.sb.block_size());
        let offset = crate::superblock::SUPERBLOCK_OFFSET;
        let Some(block) = buf.dirty.get_mut(&(offset / bs)) else {
            return Ok(()); // Inode-only plans need no superblock write.
        };
        let start = (offset % bs) as usize;
        if block.len() != bs as usize || start + 1024 > block.len() {
            return Err(Error::Corrupt("removexattr prepared superblock shape"));
        }
        let sb = &mut block[start..start + 1024];
        if u16::from_le_bytes(sb[0x38..0x3a].try_into().unwrap()) != crate::superblock::EXT4_MAGIC {
            return Err(Error::Corrupt("removexattr prepared superblock magic"));
        }
        let state = u16::from_le_bytes(sb[0x3a..0x3c].try_into().unwrap());
        sb[0x3a..0x3c].copy_from_slice(&(state & !crate::superblock::EXT4_VALID_FS).to_le_bytes());
        if self.csum.enabled {
            let checksum = crate::checksum::linux_crc32c(!0, &sb[..0x3fc]);
            sb[0x3fc..].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }

    pub(super) fn guarded_flags_bytes(&self, path: &[u8], flags: u32) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.flags_bytes_in(&mut context, path, flags)
    }

    fn flags_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        flags: u32,
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        // The inode's current flags are needed for policy; missing path still
        // wins over a requested managed-bit change. Neither refusal marks disk.
        let ino = self.resolve(path)?;
        let raw = self.plan_set_flags(ino, flags)?;
        self.commit_metadata_in(context, ino, &raw)
    }

    pub(super) fn guarded_utimens_bytes(&self, path: &[u8], times: [(i64, u32); 2]) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.utimens_bytes_in(&mut context, path, times)
    }

    pub(super) fn guarded_utimens_from(
        &self,
        r: impl Into<InodeRef>,
        times: [(i64, u32); 2],
    ) -> Result<()> {
        let mut context = self.chmod_operation()?;
        self.write_refusal()?;
        check_times(times)?; // Pure verdict before arbitrary conversion or clock.
        self.utimens_ino_in(&mut context, r.into(), times)
    }

    fn utimens_bytes_in(
        &self,
        context: &mut MountOperation<'_>,
        path: &[u8],
        times: [(i64, u32); 2],
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        // An invalid time remains EINVAL even when the path does not exist.
        check_times(times)?;
        let ino = self.resolve(path)?;
        self.utimens_ino_in(context, ino.into(), times)
    }

    fn utimens_ino_in(
        &self,
        context: &mut MountOperation<'_>,
        r: InodeRef,
        times: [(i64, u32); 2],
    ) -> Result<()> {
        self.check_chmod_context(context)?;
        self.write_refusal()?;
        check_times(times)?;
        let Some(raw) = self.plan_utimens(r, times)? else {
            // Both omitted fields still validated the live target and volume.
            return Ok(());
        };
        self.commit_metadata_in(context, r.ino, &raw)
    }
}

// Counted dot/name refusals precede arbitrary parent conversion. Path dispatch
// separately verifies its resolved parent after the second volume verdict.
fn check_rmdir_name(name: &[u8]) -> Result<()> {
    check_entry_name(name)?;
    if name == b"." {
        return Err(Error::InvalidArgument("rmdir: cannot remove ."));
    }
    if name == b".." {
        return Err(Error::DirectoryNotEmpty);
    }
    Ok(())
}

fn check_times(times: [(i64, u32); 2]) -> Result<()> {
    for (sec, nsec) in times {
        TimeUpdate::check(sec, nsec)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "guarded_chmod/needs_host/link_index_two_node_query.rs"]
mod two_node_query;

#[cfg(test)]
#[path = "guarded_chmod/needs_host/link_index_two_node_shape.rs"]
mod two_node_shape;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    struct Device {
        bytes: Mutex<Vec<u8>>,
        calls: [AtomicUsize; 4], // read, write, flush, device properties
        fail_write: AtomicUsize,
        fail_flush: AtomicUsize,
        panic_flush: AtomicUsize,
        writable: AtomicBool,
    }

    impl Device {
        fn counts(&self) -> [usize; 4] {
            std::array::from_fn(|i| self.calls[i].load(Ordering::SeqCst))
        }
        fn reset(&self) {
            for counter in &self.calls {
                counter.store(0, Ordering::SeqCst);
            }
            self.fail_write.store(0, Ordering::SeqCst);
            self.fail_flush.store(0, Ordering::SeqCst);
            self.panic_flush.store(0, Ordering::SeqCst);
        }
        fn bytes(&self) -> Vec<u8> {
            self.bytes.lock().unwrap().clone()
        }
    }

    impl BlockDevice for Device {
        fn read_at(&self, offset: u64, out: &mut [u8]) -> Result<()> {
            self.calls[0].fetch_add(1, Ordering::SeqCst);
            out.copy_from_slice(&self.bytes.lock().unwrap()[offset as usize..][..out.len()]);
            Ok(())
        }
        fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<()> {
            let n = self.calls[1].fetch_add(1, Ordering::SeqCst) + 1;
            self.bytes.lock().unwrap()[offset as usize..][..bytes.len()].copy_from_slice(bytes);
            // Fail after changing bytes: a failed callback need not mean no effect.
            if n == self.fail_write.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("injected write failure").into());
            }
            Ok(())
        }
        fn flush(&self) -> Result<()> {
            let n = self.calls[2].fetch_add(1, Ordering::SeqCst) + 1;
            assert_ne!(
                n,
                self.panic_flush.load(Ordering::SeqCst),
                "injected flush panic"
            );
            if n == self.fail_flush.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("injected flush failure").into());
            }
            Ok(())
        }
        fn size_bytes(&self) -> u64 {
            self.calls[3].fetch_add(1, Ordering::SeqCst);
            self.bytes.lock().unwrap().len() as u64
        }
        fn is_writable(&self) -> bool {
            self.calls[3].fetch_add(1, Ordering::SeqCst);
            self.writable.load(Ordering::SeqCst)
        }
    }

    struct Clock {
        calls: AtomicUsize,
        now: std::sync::atomic::AtomicI64,
        hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }

    impl crate::runtime::Runtime for Clock {
        fn now_unix_seconds(&self) -> i64 {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let hook = self.hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook();
            }
            self.now.load(Ordering::SeqCst)
        }
        fn next_inode_generation(&self) -> u32 {
            0x12345678
        }
    }

    fn scratch(flavor: features::FsFlavor) -> (Arc<Device>, Filesystem, u32) {
        scratch_with_runtime(flavor, Arc::new(crate::runtime::SystemRuntime))
    }

    fn with_clock() -> (Arc<Device>, Filesystem, u32, Arc<Clock>) {
        let clock = Arc::new(Clock {
            calls: AtomicUsize::new(0),
            now: std::sync::atomic::AtomicI64::new(1_700_000_000),
            hook: Mutex::new(None),
        });
        let (dev, fs, ino) = scratch_with_runtime(features::FsFlavor::Ext4, clock.clone());
        clock.now.store((1i64 << 31) + 10, Ordering::SeqCst);
        clock.calls.store(0, Ordering::SeqCst);
        (dev, fs, ino, clock)
    }

    fn scratch_with_runtime(
        flavor: features::FsFlavor,
        runtime: Arc<dyn crate::runtime::Runtime>,
    ) -> (Arc<Device>, Filesystem, u32) {
        let size = 32 * 1024 * 1024;
        let dev = Arc::new(Device {
            bytes: Mutex::new(vec![0; size]),
            calls: std::array::from_fn(|_| AtomicUsize::new(0)),
            fail_write: AtomicUsize::new(0),
            fail_flush: AtomicUsize::new(0),
            panic_flush: AtomicUsize::new(0),
            writable: AtomicBool::new(true),
        });
        crate::mkfs::format_filesystem_with_flavor(
            dev.as_ref(),
            None,
            Some([17; 16]),
            size as u64,
            4096,
            flavor,
        )
        .unwrap();
        let fs = Filesystem::mount_with_runtime(dev.clone(), runtime.clone()).unwrap();
        let ino = fs.apply_create_bytes(b"/f\xff", 0o640).unwrap();
        drop(fs);
        let fs = Filesystem::mount_with_runtime(dev.clone(), runtime).unwrap();
        dev.reset();
        (dev, fs, ino)
    }

    #[test]
    fn marker_flush_failure_blocks_legacy_writes_flush_and_clean_drop() {
        let (dev, fs, ino) = scratch(features::FsFlavor::Ext4);
        dev.fail_flush.store(1, Ordering::SeqCst);
        assert!(fs.guarded_chmod_ino(ino.into(), 0o600).is_err());
        dev.reset();
        let bytes = dev.bytes();
        assert!(
            fs.apply_chmod_ino(ino, 0o777).is_err(),
            "legacy write reused failed mount"
        );
        assert!(fs.flush().is_err(), "flush reused failed mount");
        drop(fs);
        assert_eq!(dev.counts(), [0; 4], "faulted close performed callbacks");
        assert_eq!(dev.bytes(), bytes, "faulted close restored clean state");
    }

    fn retired(dev: &Device, fs: Filesystem, ino: u32) {
        assert!(fs.operation_failed.load(Ordering::SeqCst));
        dev.reset();
        let bytes = dev.bytes();
        assert!(fs.guarded_chmod_bytes(b"/f\xff", 0o777).is_err());
        assert!(fs.guarded_chmod_ino(ino.into(), 0o777).is_err());
        assert!(fs.apply_chmod_ino(ino, 0o777).is_err());
        assert!(fs.flush().is_err());
        drop(fs);
        assert_eq!(dev.counts(), [0; 4]);
        assert_eq!(dev.bytes(), bytes);
    }

    #[test]
    fn byte_path_and_inode_share_mode_type_checksum_and_ctime_semantics() {
        let (dev, fs, ino, clock) = with_clock();
        let before = fs.read_inode_verified(ino).unwrap().0;
        fs.guarded_chmod_bytes(b"/f\xff", 0o16751).unwrap();
        let after = fs.read_inode_verified(ino).unwrap().0;
        assert_eq!(after.mode, crate::inode::S_IFREG | 0o6751);
        assert_eq!(after.ctime, (1i64 << 31) + 10);
        assert_ne!(after.ctime, before.ctime);
        assert_eq!(
            (after.mtime, after.atime, after.crtime, after.generation),
            (before.mtime, before.atime, before.crtime, before.generation)
        );
        fs.guarded_chmod_ino(InodeRef::new(ino, before.generation), 0o600)
            .unwrap();
        assert_eq!(
            fs.read_inode_verified(ino).unwrap().0.mode,
            crate::inode::S_IFREG | 0o600
        );
        assert_eq!(clock.calls.load(Ordering::SeqCst), 2);
        let context = fs.chmod_operation().unwrap();
        assert_eq!(context.operation.status().epoch, 3); // marker + two commits
        assert_eq!(
            context.operation.status().validity,
            crate::operation::Validity::Invalid
        );
        drop(context);
        drop(fs);
        let reopened = Filesystem::mount(dev).unwrap();
        assert_eq!(
            reopened.read_inode_verified(ino).unwrap().0.mode,
            crate::inode::S_IFREG | 0o600
        );
    }

    #[test]
    fn directory_type_survives_private_chmod() {
        let (_, fs, _) = scratch(features::FsFlavor::Ext4);
        fs.guarded_chmod_ino(2.into(), 0o10640).unwrap();
        assert_eq!(
            fs.read_inode_verified(2).unwrap().0.mode,
            crate::inode::S_IFDIR | 0o640
        );
    }

    #[test]
    fn overlap_refuses_both_entries_before_any_callback_or_buffer_change() {
        let (dev, fs, ino, clock) = with_clock();
        let context = fs.chmod_operation().unwrap();
        let status = context.operation.status();
        let bytes = dev.bytes();
        let flags = fs.uninit_cleared.lock().unwrap().cleared.clone();
        assert!(matches!(
            fs.guarded_chmod_bytes(b"/f\xff", 0o600),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            fs.guarded_chmod_ino(ino.into(), 0o600),
            Err(Error::Unsupported(_))
        ));
        assert_eq!(dev.counts(), [0; 4]);
        assert_eq!(clock.calls.load(Ordering::SeqCst), 0);
        assert_eq!(dev.bytes(), bytes);
        assert_eq!(fs.uninit_cleared.lock().unwrap().cleared, flags);
        assert_eq!(context.operation.status(), status);
        drop(context);
        fs.guarded_chmod_ino(ino.into(), 0o600).unwrap();
    }

    #[test]
    fn foreign_mount_context_refuses_before_any_callback() {
        let (a, first, _, clock_a) = with_clock();
        let (b, second, ino, clock_b) = with_clock();
        let mut context = first.chmod_operation().unwrap();
        let status = context.operation.status();
        let bytes_a = a.bytes();
        let bytes_b = b.bytes();
        assert!(matches!(
            second.chmod_bytes_in(&mut context, b"/f\xff", 0o600),
            Err(Error::Stale)
        ));
        assert!(matches!(
            second.chmod_ino_in(&mut context, ino.into(), 0o600),
            Err(Error::Stale)
        ));
        assert_eq!((a.counts(), b.counts()), ([0; 4], [0; 4]));
        assert_eq!(
            (
                clock_a.calls.load(Ordering::SeqCst),
                clock_b.calls.load(Ordering::SeqCst)
            ),
            (0, 0)
        );
        assert_eq!((a.bytes(), b.bytes()), (bytes_a, bytes_b));
        assert_eq!(context.operation.status(), status);
    }

    #[test]
    fn callback_worker_reentry_refuses_without_deadlock_or_extra_callbacks() {
        let (dev, fs, ino, clock) = with_clock();
        let fs = Arc::new(fs);
        let weak = Arc::downgrade(&fs);
        let observed_dev = dev.clone();
        *clock.hook.lock().unwrap() = Some(Arc::new(move || {
            let fs = weak.upgrade().unwrap();
            let before = observed_dev.counts();
            let (send, receive) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                send.send(matches!(
                    fs.guarded_chmod_bytes(b"/f\xff", 0o777),
                    Err(Error::Unsupported(_))
                ))
                .unwrap();
            });
            assert!(receive
                .recv_timeout(Duration::from_secs(5))
                .expect("callback worker blocked"));
            worker.join().unwrap();
            assert_eq!(observed_dev.counts(), before);
        }));
        fs.guarded_chmod_ino(ino.into(), 0o600).unwrap();
        assert_eq!(clock.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrent_mount_entries_allow_only_one_held_context() {
        let (dev, fs, ino) = scratch(features::FsFlavor::Ext4);
        let fs = Arc::new(fs);
        let held = fs.chmod_operation().unwrap();
        let (send, receive) = mpsc::channel();
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let fs = fs.clone();
                let send = send.clone();
                std::thread::spawn(move || {
                    send.send(matches!(
                        fs.guarded_chmod_ino(ino.into(), 0o600),
                        Err(Error::Unsupported(_))
                    ))
                    .unwrap()
                })
            })
            .collect();
        for _ in 0..4 {
            assert!(receive.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(dev.counts(), [0; 4]);
        drop(held);
        fs.guarded_chmod_ino(ino.into(), 0o600).unwrap();
    }

    #[test]
    fn stale_generation_and_missing_path_leave_device_flags_and_health_untouched() {
        let (dev, fs, ino, clock) = with_clock();
        let bytes = dev.bytes();
        let flags = fs.uninit_cleared.lock().unwrap().cleared.clone();
        assert!(matches!(
            fs.guarded_chmod_ino(InodeRef::new(ino, 0), 0o600),
            Err(Error::Stale)
        ));
        assert!(matches!(
            fs.guarded_chmod_bytes(b"/missing", 0o600),
            Err(Error::NotFound)
        ));
        assert_eq!(clock.calls.load(Ordering::SeqCst), 0);
        assert_eq!(&dev.counts()[1..3], &[0, 0]);
        assert_eq!(dev.bytes(), bytes);
        assert_eq!(fs.uninit_cleared.lock().unwrap().cleared, flags);
        let context = fs.chmod_operation().unwrap();
        assert_eq!(context.operation.status().epoch, 0);
        drop(context);
        fs.guarded_chmod_ino(ino.into(), 0o600).unwrap();
    }

    #[test]
    fn readonly_casefold_and_unsupported_features_refuse_before_planning() {
        for profile in 0..4 {
            let (dev, mut fs, ino, clock) = with_clock();
            match profile {
                0 => dev.writable.store(false, Ordering::SeqCst),
                1 => fs.sb.feature_incompat |= features::Incompat::CASEFOLD.bits(),
                2 => fs.sb.feature_ro_compat |= features::RoCompat::QUOTA.bits(),
                _ => fs.replay_pending.store(true, Ordering::SeqCst),
            }
            let bytes = dev.bytes();
            assert!(fs.guarded_chmod_ino(ino.into(), 0o600).is_err());
            assert!(fs.guarded_chmod_bytes(b"/f\xff", 0o600).is_err());
            assert_eq!(&dev.counts()[..3], &[0; 3]);
            assert_eq!(clock.calls.load(Ordering::SeqCst), 0);
            assert_eq!(dev.bytes(), bytes);
            assert!(!fs.marked_not_clean.load(Ordering::SeqCst));
            assert!(!fs.operation_failed.load(Ordering::SeqCst));
        }
    }

    fn all_faults(flavor: features::FsFlavor, flush: bool) {
        let (dev, fs, ino) = scratch(flavor);
        fs.guarded_chmod_ino(ino.into(), 0o600).unwrap();
        let total = dev.counts()[if flush { 2 } else { 1 }];
        assert!(total >= 2, "marker and commit must both execute");
        drop(fs);
        for nth in 1..=total {
            let (dev, fs, ino) = scratch(flavor);
            if flush {
                &dev.fail_flush
            } else {
                &dev.fail_write
            }
            .store(nth, Ordering::SeqCst);
            assert!(
                fs.guarded_chmod_ino(ino.into(), 0o600).is_err(),
                "fault {nth}/{total} was not reached"
            );
            if nth == 1 {
                assert!(!fs.direct_commit_failed.load(Ordering::SeqCst));
            }
            retired(&dev, fs, ino);
        }
    }

    #[test]
    fn every_direct_marker_and_commit_write_failure_retires_mount() {
        all_faults(features::FsFlavor::Ext4, false);
    }
    #[test]
    fn every_direct_marker_and_commit_flush_failure_retires_mount() {
        all_faults(features::FsFlavor::Ext4, true);
    }
    #[test]
    fn every_journal_marker_and_commit_write_failure_retires_mount() {
        all_faults(features::FsFlavor::Ext3, false);
    }
    #[test]
    fn every_journal_marker_and_commit_flush_failure_retires_mount() {
        all_faults(features::FsFlavor::Ext3, true);
    }

    #[test]
    fn caught_effect_panic_latches_even_while_context_remains_alive() {
        let (dev, fs, ino) = scratch(features::FsFlavor::Ext4);
        let mut context = fs.chmod_operation().unwrap();
        dev.panic_flush.store(1, Ordering::SeqCst);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fs.chmod_ino_in(
                &mut context,
                ino.into(),
                0o600
            )))
            .is_err()
        );
        assert_eq!(context.operation.status().health, Health::Uncertain);
        assert!(fs.operation_failed.load(Ordering::SeqCst));
        assert!(fs.flush().is_err());
        drop(context); // The mutex need not be poisoned; health still forbids reuse.
        retired(&dev, fs, ino);
    }

    #[test]
    fn marker_and_commit_unwind_latch_before_outer_catcher() {
        for nth in [1, 2] {
            let (dev, fs, ino) = scratch(features::FsFlavor::Ext4);
            dev.panic_flush.store(nth, Ordering::SeqCst);
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || fs.guarded_chmod_ino(ino.into(), 0o600)
            ))
            .is_err());
            assert!(matches!(fs.operation.try_enter(), Err(Error::Corrupt(_))));
            retired(&dev, fs, ino);
        }
    }

    #[test]
    fn planning_callback_unwind_also_retires_mount() {
        let (dev, fs, ino, clock) = with_clock();
        *clock.hook.lock().unwrap() = Some(Arc::new(|| panic!("injected clock panic")));
        let before = dev.bytes();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || fs.guarded_chmod_bytes(b"/f\xff", 0o600)
        ))
        .is_err());
        assert_eq!(dev.bytes(), before);
        retired(&dev, fs, ino);
    }

    #[test]
    fn refresh_and_new_control_cannot_clear_mount_failure() {
        let (dev, mut fs, ino) = scratch(features::FsFlavor::Ext4);
        dev.fail_flush.store(1, Ordering::SeqCst);
        assert!(fs.guarded_chmod_ino(ino.into(), 0o600).is_err());
        dev.reset();
        fs.refresh_metadata().unwrap(); // Maintenance remains externally serialized.
        fs.operation = crate::operation::Control::new();
        retired(&dev, fs, ino);
    }

    #[test]
    fn later_planning_refusal_keeps_prior_effect_versions_and_dirty_marker() {
        let (dev, fs, ino) = scratch(features::FsFlavor::Ext4);
        let mut context = fs.chmod_operation().unwrap();
        fs.chmod_ino_in(&mut context, ino.into(), 0o600).unwrap();
        let status = context.operation.status();
        let bytes = dev.bytes();
        assert!(matches!(
            fs.chmod_bytes_in(&mut context, b"/missing", 0o777),
            Err(Error::NotFound)
        ));
        assert_eq!(context.operation.status(), status);
        assert_eq!(dev.bytes(), bytes);
        assert!(fs.marked_not_clean.load(Ordering::SeqCst));
        drop(context);
        assert!(!fs.operation_failed.load(Ordering::SeqCst));
        drop(fs);
        let bytes = dev.bytes();
        let state = u16::from_le_bytes(bytes[1024 + 0x3a..1024 + 0x3c].try_into().unwrap());
        assert_ne!(state & crate::superblock::EXT4_VALID_FS, 0);
    }

    mod chown_calls;
    mod create_calls;
    mod flags_calls;
    mod link_calls;
    mod mkdir_calls;
    mod policy_rmdir_calls;
    mod policy_unlink_calls;
    mod public_calls;
    mod pwrite_calls;
    mod removexattr_calls;
    mod rmdir_calls;
    mod setxattr_calls;
    mod truncate_calls;
    mod unlink_calls;
    mod utimens_calls;

    mod policy_mkdir_calls;

    mod policy_create_calls;
    mod policy_link_calls;
}

#[cfg(test)]
mod needs_host;

#[cfg(test)]
mod owner_report;

#[cfg(test)]
mod timestamp_report;

#[cfg(test)]
mod zero_extra_fixture;
