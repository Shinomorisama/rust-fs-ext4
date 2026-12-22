//! Windows-facing directory view of the private copy session.

use super::Probe;
use anyhow::{Context as _, Result};
use fs_ext4::Superblock;
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::Arc;
use widestring::U16CStr;
use windows::Win32::Foundation::{STATUS_IO_DEVICE_ERROR, STATUS_OBJECT_NAME_NOT_FOUND};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::{GetLogicalDrives, FILE_FLAG_BACKUP_SEMANTICS};
use winfsp::filesystem::{FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, VolumeInfo};
use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
use winfsp::Result as FspResult;
use winfsp_sys::FILE_ACCESS_RIGHTS;

const MOUNT_POINT: &str = "X:";
const DRIVE_MASK: u32 = 1 << (b'X' - b'A');

struct Context {
    probe: Arc<Probe>,
    queried: Arc<AtomicU8>,
    total_size: u64,
    free_size: u64,
}

impl Context {
    fn directory(&self, name: &U16CStr) -> FspResult<FileInfo> {
        let (path, flag) = match name.to_string_lossy().as_str() {
            "" | "\\" => (b"/".as_slice(), 1),
            "\\fold_small" => (b"/fold_small".as_slice(), 2),
            _ => return Err(STATUS_OBJECT_NAME_NOT_FOUND.into()),
        };
        let (inode, attr) = self
            .probe
            .stat_directory(path)
            .map_err(|_| STATUS_IO_DEVICE_ERROR)?;
        self.queried.fetch_or(flag, Relaxed);
        Ok(FileInfo {
            file_attributes: FILE_ATTRIBUTE_DIRECTORY.0,
            allocation_size: attr.blocks * 512,
            file_size: attr.size,
            index_number: u64::from(inode.ino),
            ..FileInfo::default()
        })
    }
}

impl FileSystemContext for Context {
    type FileContext = FileInfo;

    fn get_volume_info(&self, info: &mut VolumeInfo) -> FspResult<()> {
        info.total_size = self.total_size;
        info.free_size = self.free_size;
        info.set_volume_label("ext4");
        Ok(())
    }

    fn get_security_by_name(
        &self,
        name: &U16CStr,
        _descriptor: Option<&mut [c_void]>,
        _reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> FspResult<FileSecurity> {
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: self.directory(name)?.file_attributes,
        })
    }

    fn open(
        &self,
        name: &U16CStr,
        _create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        info: &mut OpenFileInfo,
    ) -> FspResult<Self::FileContext> {
        let metadata = self.directory(name)?;
        *info.as_mut() = metadata.clone();
        Ok(metadata)
    }

    fn get_file_info(&self, context: &Self::FileContext, info: &mut FileInfo) -> FspResult<()> {
        *info = context.clone();
        Ok(())
    }

    fn close(&self, _context: Self::FileContext) {}
}

fn drive_present() -> io::Result<bool> {
    // GetLogicalDrives has no arguments and returns zero on error.
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(drives & DRIVE_MASK != 0)
}

pub(super) fn check_lifecycle(probe: Probe, fixture: &Superblock) -> Result<Probe> {
    anyhow::ensure!(
        !drive_present()?,
        "WinFsp probe mount point X: is already in use"
    );
    let _init = winfsp::winfsp_init().map_err(|e| anyhow::anyhow!("initialize WinFsp: {e}"))?;
    let probe = Arc::new(probe);
    let queried = Arc::new(AtomicU8::new(0));
    let block_size = u64::from(fixture.block_size());
    let mut params = VolumeParams::new();
    params
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .read_only_volume(true)
        .filesystem_name("ext4");
    let mut host = FileSystemHost::<_, FineGuard>::new(
        params,
        Context {
            probe: Arc::clone(&probe),
            queried: Arc::clone(&queried),
            total_size: fixture.blocks_count * block_size,
            free_size: fixture.free_blocks_count * block_size,
        },
    )
    .map_err(|e| anyhow::anyhow!("create WinFsp probe host: {e}"))?;
    host.mount(MOUNT_POINT)
        .map_err(|e| anyhow::anyhow!("mount WinFsp probe at X: {e}"))?;
    let observed = host
        .start()
        .map_err(|e| anyhow::anyhow!("start WinFsp probe host: {e}"))
        .and_then(|()| {
            let paths = check_mounted_paths();
            host.stop();
            paths
        });
    host.unmount();
    drop(host);
    anyhow::ensure!(!drive_present()?, "WinFsp probe drive is still mounted");
    observed?;
    anyhow::ensure!(
        queried.load(Relaxed) == 3,
        "Windows did not query both probe directories"
    );
    println!("Windows queried X:\\ and X:\\fold_small through the private WinFsp host");
    Arc::try_unwrap(probe).map_err(|_| anyhow::anyhow!("WinFsp host retained the probe session"))
}

fn check_mounted_paths() -> Result<()> {
    let root = Path::new("X:\\");
    anyhow::ensure!(drive_present()?, "WinFsp did not publish drive X:");
    for path in [root.to_path_buf(), root.join("fold_small")] {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
            .with_context(|| format!("open WinFsp directory {}", path.display()))?;
        anyhow::ensure!(
            directory
                .metadata()
                .with_context(|| format!("query WinFsp directory {}", path.display()))?
                .is_dir(),
            "{} is not a directory",
            path.display()
        );
    }
    anyhow::ensure!(
        matches!(fs::metadata(root.join("fold_large")), Err(error) if error.kind() == io::ErrorKind::NotFound),
        "WinFsp exposed a path outside the probe view"
    );
    Ok(())
}
