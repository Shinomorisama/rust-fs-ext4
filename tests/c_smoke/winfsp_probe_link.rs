//! Linked into the pinned adapter executable by the Windows build check.

use fs_ext4::capi::fs_ext4_blockdev_cfg_t;
use fs_ext4::fs::{WinFspCopyProbe, WinFspProbeFile};
use fs_ext4::inode::Inode;
use fs_ext4::{InodeRef, Result};
use std::fs::File;
use std::hint::black_box;

type Probe = WinFspCopyProbe<File>;
type Opened = (WinFspProbeFile, Inode);

pub(crate) fn check_signatures() {
    let mount: unsafe fn(Box<File>, fs_ext4_blockdev_cfg_t) -> Result<Probe> = Probe::mount;
    let create: fn(&mut Probe) -> Result<Opened> = Probe::create;
    let reopen: fn(&Probe, &[u8]) -> Result<Opened> = Probe::reopen;
    let inode: fn(&WinFspProbeFile) -> InodeRef = WinFspProbeFile::inode;
    let stat: fn(&Probe, &WinFspProbeFile) -> Result<Inode> = Probe::stat;
    let resize: fn(&Probe, &WinFspProbeFile, u64) -> Result<Inode> = Probe::resize_empty;
    let write: fn(&Probe, &WinFspProbeFile, &[u8]) -> Result<Inode> = Probe::write_sparse;
    let set_mtime: fn(&Probe, &WinFspProbeFile, i64, u32) -> Result<Inode> = Probe::set_mtime;
    let flush: fn(&Probe) -> Result<()> = Probe::flush;
    let finish: fn(Probe) -> Result<()> = Probe::finish;

    // Keep the function references in the executable without opening an image.
    black_box((
        mount, create, reopen, inode, stat, resize, write, set_mtime, flush, finish,
    ));
}
