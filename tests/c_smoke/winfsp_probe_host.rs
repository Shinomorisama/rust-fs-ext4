//! WinFsp callbacks for the disposable checked copy image.

use super::{copy_payload, IoCounts, Probe, COPY_MTIME, COPY_SIZE};
use anyhow::{Context as _, Result};
use fs_ext4::block_io::FileDevice;
use fs_ext4::features::Incompat;
use fs_ext4::fs::WinFspProbeFile;
use fs_ext4::inode::Inode;
use fs_ext4::{jbd2, Error, Filesystem, InodeRef, Superblock};
use std::ffi::c_void;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use widestring::{U16CStr, U16CString};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_IO_DEVICE, STATUS_ACCESS_DENIED,
    STATUS_INVALID_PARAMETER, STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
};
use windows_sys::Win32::Storage::FileSystem::{
    CopyFileW, GetLogicalDrives, FILE_FLAG_BACKUP_SEMANTICS,
};
use winfsp::filesystem::{FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, VolumeInfo};
use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
use winfsp::{FspError, Result as FspResult};
use winfsp_fs_skeleton::translate::{filetime_to_unix, unix_to_filetime};
use winfsp_sys::{FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES};

const MOUNT_POINT: &str = "X:";
const DRIVE_MASK: u32 = 1 << (b'X' - b'A');
const PARENT: &str = "\\fold_small\\";
const STORED: &str = "Copy-Probe.bin";
const ALIAS: &str = "copy-probe.bin";
const DIRECTORY_FILE: u32 = 0x0001;
const DELETE_ON_CLOSE: u32 = 0x1000;
const DELETE_ACCESS: u32 = 0x10000;

#[derive(Clone, Copy)]
enum FlushMode {
    Succeed,
    Fail,
}

#[derive(Clone, Copy)]
pub(super) enum CopyMode {
    Scripted,
    FailedFlush,
    Native,
    External,
}

impl CopyMode {
    fn is_native(self) -> bool {
        matches!(self, Self::Native | Self::External)
    }
}

type CopyTrace = Arc<Mutex<Vec<String>>>;

struct FlushObservation {
    after: [usize; 3],
    windows_error: i32,
}

fn device_counts(counts: &IoCounts) -> [usize; 3] {
    [
        counts.writes.load(Relaxed),
        counts.flushes.load(Relaxed),
        counts.failed_flushes.load(Relaxed),
    ]
}

#[derive(Default)]
struct Observations {
    directories: u8,
    created: Option<InodeRef>,
    reopened: Option<InodeRef>,
    sparse_sectors: Option<u64>,
    written_sectors: u64,
    atime_ns: Option<i128>,
}

struct Session {
    probe: Probe,
    observed: Observations,
}

struct Context {
    session: Arc<Mutex<Session>>,
    writable: bool,
    native_copy: bool,
    total_size: u64,
    free_size: u64,
    trace: Option<CopyTrace>,
}

enum Handle {
    Directory(FileInfo),
    File(WinFspProbeFile),
}

impl Handle {
    fn inode(&self) -> Option<InodeRef> {
        match self {
            Self::Directory(_) => None,
            Self::File(file) => Some(file.inode()),
        }
    }
}

fn record(trace: &CopyTrace, line: String) {
    trace
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(line);
}

fn probe_error(error: Error) -> FspError {
    match error {
        Error::NotFound => STATUS_OBJECT_NAME_NOT_FOUND.into(),
        Error::AlreadyExists => STATUS_OBJECT_NAME_COLLISION.into(),
        Error::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED.into(),
        Error::InvalidArgument(_) | Error::Unsupported(_) => STATUS_INVALID_PARAMETER.into(),
        _ => STATUS_IO_DEVICE_ERROR.into(),
    }
}

fn file_info(inode: InodeRef, attr: &Inode) -> FileInfo {
    FileInfo {
        file_attributes: if attr.is_dir() {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        },
        allocation_size: attr.blocks * 512,
        file_size: attr.size,
        creation_time: unix_to_filetime(attr.crtime, attr.crtime_nsec),
        last_access_time: unix_to_filetime(attr.atime, attr.atime_nsec),
        last_write_time: unix_to_filetime(attr.mtime, attr.mtime_nsec),
        change_time: unix_to_filetime(attr.ctime, attr.ctime_nsec),
        index_number: u64::from(inode.ino),
        ..FileInfo::default()
    }
}

fn file_name(path: &str) -> FspResult<&str> {
    path.strip_prefix(PARENT)
        .filter(|name| name.eq_ignore_ascii_case(STORED))
        .ok_or_else(|| STATUS_OBJECT_NAME_NOT_FOUND.into())
}

fn check_open_options(options: u32, access: FILE_ACCESS_RIGHTS) -> FspResult<()> {
    if options & DELETE_ON_CLOSE != 0 || access & DELETE_ACCESS != 0 {
        return Err(STATUS_ACCESS_DENIED.into());
    }
    Ok(())
}

impl Session {
    fn directory(&mut self, name: &str) -> FspResult<Option<FileInfo>> {
        let (path, flag) = match name {
            "" | "\\" => (b"/".as_slice(), 1),
            "\\fold_small" => (b"/fold_small".as_slice(), 2),
            _ => return Ok(None),
        };
        let (inode, attr) = self.probe.stat_directory(path).map_err(probe_error)?;
        self.observed.directories |= flag;
        Ok(Some(file_info(inode, &attr)))
    }
}

impl Context {
    fn trace_result<T>(
        &self,
        operation: &str,
        request: std::fmt::Arguments<'_>,
        inode: Option<InodeRef>,
        result: &FspResult<T>,
    ) {
        if let Some(trace) = &self.trace {
            let status = result.as_ref().err().map_or(0, FspError::to_ntstatus);
            let identity = inode.map_or_else(String::new, |inode| {
                format!(
                    " inode={} generation={}",
                    inode.ino,
                    inode.generation.unwrap_or_default()
                )
            });
            record(
                trace,
                format!(
                    "op={operation} status=0x{:08x}{identity} {request}",
                    status as u32
                ),
            );
        }
    }

    fn session(&self) -> FspResult<MutexGuard<'_, Session>> {
        self.session
            .lock()
            .map_err(|_| STATUS_IO_DEVICE_ERROR.into())
    }

    fn require_write(&self) -> FspResult<()> {
        if !self.writable {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        Ok(())
    }

    fn writable_file<'a>(&self, handle: &'a Handle) -> FspResult<&'a WinFspProbeFile> {
        self.require_write()?;
        match handle {
            Handle::File(file) => Ok(file),
            Handle::Directory(_) => Err(STATUS_ACCESS_DENIED.into()),
        }
    }
}

impl FileSystemContext for Context {
    type FileContext = Handle;

    fn get_volume_info(&self, info: &mut VolumeInfo) -> FspResult<()> {
        info.total_size = self.total_size;
        info.free_size = self.free_size - self.session()?.observed.written_sectors * 512;
        info.set_volume_label("ext4");
        Ok(())
    }

    fn get_security_by_name(
        &self,
        name: &U16CStr,
        _descriptor: Option<&mut [c_void]>,
        _reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> FspResult<FileSecurity> {
        let name = name.to_string_lossy();
        let mut session = self.session()?;
        let attributes = if let Some(info) = session.directory(&name)? {
            info.file_attributes
        } else {
            let name = file_name(&name)?;
            session.probe.reopen(name.as_bytes()).map_err(probe_error)?;
            FILE_ATTRIBUTE_NORMAL.0
        };
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes,
        })
    }

    fn open(
        &self,
        name: &U16CStr,
        options: u32,
        access: FILE_ACCESS_RIGHTS,
        info: &mut OpenFileInfo,
    ) -> FspResult<Handle> {
        let result = (|| {
            check_open_options(options, access)?;
            let name = name.to_string_lossy();
            let mut session = self.session()?;
            if let Some(metadata) = session.directory(&name)? {
                *info.as_mut() = metadata.clone();
                return Ok(Handle::Directory(metadata));
            }
            let name = file_name(&name)?;
            if options & DIRECTORY_FILE != 0 {
                return Err(STATUS_INVALID_PARAMETER.into());
            }
            let (file, attr) = session.probe.reopen(name.as_bytes()).map_err(probe_error)?;
            if name == ALIAS {
                session.observed.reopened = Some(file.inode());
            }
            *info.as_mut() = file_info(file.inode(), &attr);
            Ok(Handle::File(file))
        })();
        let path = name.to_string_lossy();
        if path.starts_with(PARENT) {
            self.trace_result(
                "open",
                format_args!("alias={}", path.strip_prefix(PARENT) == Some(ALIAS)),
                result.as_ref().ok().and_then(Handle::inode),
                &result,
            );
        }
        result
    }

    fn create(
        &self,
        path: &U16CStr,
        options: u32,
        access: FILE_ACCESS_RIGHTS,
        attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _descriptor: Option<&[c_void]>,
        allocation: u64,
        extra: Option<&[u8]>,
        reparse: bool,
        info: &mut OpenFileInfo,
    ) -> FspResult<Handle> {
        let path = path.to_string_lossy();
        let result = (|| {
            self.require_write()?;
            check_open_options(options, access)?;
            if options & DIRECTORY_FILE != 0
                || allocation != 0
                || extra.is_some_and(|data| !data.is_empty())
                || reparse
                || attributes & !(FILE_ATTRIBUTE_NORMAL.0 | FILE_ATTRIBUTE_ARCHIVE.0) != 0
            {
                return Err(STATUS_INVALID_PARAMETER.into());
            }
            let name = file_name(&path)?;
            let mut session = self.session()?;
            if name != STORED {
                // Only the stored spelling can create the probe file. A
                // checked lookup distinguishes a duplicate alias from absence.
                session.probe.reopen(name.as_bytes()).map_err(probe_error)?;
                return Err(STATUS_OBJECT_NAME_COLLISION.into());
            }
            let (file, attr) = session.probe.create().map_err(probe_error)?;
            session.observed.created = Some(file.inode());
            *info.as_mut() = file_info(file.inode(), &attr);
            Ok(Handle::File(file))
        })();
        self.trace_result(
            "create",
            format_args!("allocation={allocation} options={options:#x} attributes={attributes:#x}"),
            result.as_ref().ok().and_then(Handle::inode),
            &result,
        );
        result
    }

    fn get_file_info(&self, handle: &Handle, info: &mut FileInfo) -> FspResult<()> {
        *info = match handle {
            Handle::Directory(directory) => directory.clone(),
            Handle::File(file) => {
                let attr = self.session()?.probe.stat(file).map_err(probe_error)?;
                file_info(file.inode(), &attr)
            }
        };
        Ok(())
    }

    fn set_file_size(
        &self,
        handle: &Handle,
        size: u64,
        allocation: bool,
        info: &mut FileInfo,
    ) -> FspResult<()> {
        let result = (|| {
            let file = self.writable_file(handle)?;
            if allocation || size != COPY_SIZE {
                return Err(STATUS_INVALID_PARAMETER.into());
            }
            let mut session = self.session()?;
            let attr = session
                .probe
                .resize_empty(file, size)
                .map_err(probe_error)?;
            session.observed.sparse_sectors = Some(attr.blocks);
            *info = file_info(file.inode(), &attr);
            Ok(())
        })();
        self.trace_result(
            "resize",
            format_args!("size={size} allocation={allocation}"),
            handle.inode(),
            &result,
        );
        result
    }

    fn write(
        &self,
        handle: &Handle,
        data: &[u8],
        offset: u64,
        append: bool,
        constrained: bool,
        info: &mut FileInfo,
    ) -> FspResult<u32> {
        let result = (|| {
            let file = self.writable_file(handle)?;
            if offset != 0 || append || constrained || data.len() as u64 != COPY_SIZE {
                return Err(STATUS_INVALID_PARAMETER.into());
            }
            let mut session = self.session()?;
            let attr = session
                .probe
                .write_sparse(file, data)
                .map_err(probe_error)?;
            session.observed.written_sectors = attr.blocks;
            *info = file_info(file.inode(), &attr);
            Ok(data.len() as u32)
        })();
        self.trace_result(
            "write",
            format_args!(
                "offset={offset} requested={} written={} append={append} constrained={constrained}",
                data.len(),
                result.as_ref().copied().unwrap_or_default()
            ),
            handle.inode(),
            &result,
        );
        result
    }

    fn set_basic_info(
        &self,
        handle: &Handle,
        attributes: u32,
        creation_time: u64,
        access_time: u64,
        write_time: u64,
        change_time: u64,
        info: &mut FileInfo,
    ) -> FspResult<()> {
        let result = (|| {
            let file = self.writable_file(handle)?;
            if !matches!(attributes, 0 | u32::MAX) || access_time != 0 {
                return Err(STATUS_INVALID_PARAMETER.into());
            }
            let mut session = self.session()?;
            // CopyFileW can bundle creation and change times with the
            // source mtime. Accept that shape only for this completed
            // native probe copy and use the checked mtime transaction.
            let native_timestamp = self.native_copy
                && session.observed.written_sectors == 16
                && session.observed.atime_ns.is_none()
                && write_time == unix_to_filetime(COPY_MTIME.0, COPY_MTIME.1);
            if (creation_time != 0 || change_time != 0) && !native_timestamp {
                return Err(STATUS_INVALID_PARAMETER.into());
            }
            let before = session.probe.stat(file).map_err(probe_error)?;
            let Some(time) = filetime_to_unix(write_time) else {
                *info = file_info(file.inode(), &before);
                return Ok(());
            };
            let after = session
                .probe
                .set_mtime(file, time.secs, time.nsec)
                .map_err(probe_error)?;
            if (
                after.atime,
                after.atime_nsec,
                after.crtime,
                after.crtime_nsec,
            ) != (
                before.atime,
                before.atime_nsec,
                before.crtime,
                before.crtime_nsec,
            ) {
                return Err(STATUS_IO_DEVICE_ERROR.into());
            }
            session.observed.atime_ns =
                Some(i128::from(before.atime) * 1_000_000_000 + i128::from(before.atime_nsec));
            *info = file_info(file.inode(), &after);
            Ok(())
        })();
        self.trace_result(
            "timestamp",
            format_args!("attributes={attributes:#x} birth={creation_time} atime={access_time} mtime={write_time} change={change_time}"),
            handle.inode(),
            &result,
        );
        result
    }

    fn flush(&self, handle: Option<&Handle>, info: &mut FileInfo) -> FspResult<()> {
        let result = (|| {
            self.require_write()?;
            let session = self.session()?;
            session.probe.flush().map_err(probe_error)?;
            if let Some(Handle::File(file)) = handle {
                let attr = session.probe.stat(file).map_err(probe_error)?;
                *info = file_info(file.inode(), &attr);
            }
            Ok(())
        })();
        let inode = handle.and_then(Handle::inode);
        self.trace_result(
            "flush",
            format_args!("file={}", inode.is_some()),
            inode,
            &result,
        );
        result
    }

    fn close(&self, context: Handle) {
        if let (Some(trace), Some(inode)) = (&self.trace, context.inode()) {
            record(
                trace,
                format!(
                    "op=close status=void inode={} generation={}",
                    inode.ino,
                    inode.generation.unwrap_or_default()
                ),
            );
        }
    }
}

fn drive_present() -> io::Result<bool> {
    // GetLogicalDrives has no arguments and returns zero on error.
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(drives & DRIVE_MASK != 0)
}

fn serve(
    probe: Probe,
    fixture: &Superblock,
    copy: Option<(&IoCounts, CopyMode, &Path)>,
    trace: Option<CopyTrace>,
) -> Result<(Session, Option<FlushObservation>)> {
    anyhow::ensure!(
        !drive_present()?,
        "WinFsp probe mount point X: is already in use"
    );
    let _init = winfsp::winfsp_init().map_err(|e| anyhow::anyhow!("initialize WinFsp: {e}"))?;
    let session = Arc::new(Mutex::new(Session {
        probe,
        observed: Observations::default(),
    }));
    let block_size = u64::from(fixture.block_size());
    let mut params = VolumeParams::new();
    params
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .file_info_timeout(0)
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .read_only_volume(copy.is_none())
        .filesystem_name("ext4");
    let mut host = FileSystemHost::<_, FineGuard>::new(
        params,
        Context {
            session: Arc::clone(&session),
            writable: copy.is_some(),
            native_copy: copy.is_some_and(|(_, mode, _)| mode.is_native()),
            total_size: fixture.blocks_count * block_size,
            free_size: fixture.free_blocks_count * block_size,
            trace: trace.clone(),
        },
    )
    .map_err(|e| anyhow::anyhow!("create WinFsp probe host: {e}"))?;
    host.mount(MOUNT_POINT)
        .map_err(|e| anyhow::anyhow!("mount WinFsp probe at X: {e}"))?;
    let observed = host
        .start()
        .map_err(|e| anyhow::anyhow!("start WinFsp probe host: {e}"))
        .and_then(|()| {
            let paths = check_mounted_paths().and_then(|()| {
                copy.map(|(counts, mode, released)| match mode {
                    CopyMode::Scripted => copy_through_windows(counts, FlushMode::Succeed),
                    CopyMode::FailedFlush => copy_through_windows(counts, FlushMode::Fail),
                    CopyMode::Native => copy_native(counts, released, trace.as_ref()),
                    CopyMode::External => serve_external(counts, trace.as_ref().unwrap()),
                })
                .transpose()
            });
            host.stop();
            if let Some(trace) = &trace {
                record(trace, "op=host_stopped status=0x00000000".to_owned());
            }
            paths
        });
    host.unmount();
    drop(host);
    anyhow::ensure!(!drive_present()?, "WinFsp probe drive is still mounted");
    if let Some(trace) = &trace {
        record(trace, "op=drive_removed status=0x00000000".to_owned());
    }
    let flush = observed?;
    let session = Arc::try_unwrap(session)
        .map_err(|_| anyhow::anyhow!("WinFsp host retained the probe session"))?
        .into_inner()
        .map_err(|_| anyhow::anyhow!("WinFsp probe lock poisoned"))?;
    anyhow::ensure!(
        session.observed.directories == 3,
        "Windows did not query both probe directories"
    );
    Ok((session, flush))
}

pub(super) fn check_lifecycle(probe: Probe, fixture: &Superblock) -> Result<Probe> {
    let (session, _) = serve(probe, fixture, None, None)?;
    println!("Windows queried X:\\ and X:\\fold_small through the private WinFsp host");
    Ok(session.probe)
}

pub(super) fn check_copy(
    probe: Probe,
    fixture: &Superblock,
    counts: &IoCounts,
    released: &Path,
    mode: CopyMode,
) -> Result<()> {
    let trace = mode.is_native().then(|| Arc::new(Mutex::new(Vec::new())));
    let result = serve(
        probe,
        fixture,
        Some((counts, mode, released)),
        trace.clone(),
    );
    if let Some(trace) = &trace {
        save_native_trace(trace, released)?;
    }
    let (Session { probe, observed }, flush) = result?;
    let flush = flush.context("Windows file flush did not run")?;
    let inode = observed
        .created
        .context("WinFsp create callback did not run")?;
    anyhow::ensure!(
        observed.reopened == Some(inode),
        "WinFsp alias did not reopen the created inode"
    );
    anyhow::ensure!(
        observed.sparse_sectors == Some(0) && observed.written_sectors == 16,
        "unexpected sparse or written allocation"
    );
    let generation = inode.generation.context("probe inode lacks a generation")?;
    let atime_ns = observed
        .atime_ns
        .context("WinFsp timestamp callback did not run")?;
    let (attr, sidecar, recovery) = if matches!(mode, CopyMode::FailedFlush) {
        anyhow::ensure!(
            matches!(probe.finish(), Err(Error::ReadOnly)),
            "finish did not refuse the failed session"
        );
        anyhow::ensure!(
            device_counts(counts) == flush.after,
            "drive removal or refused finish performed additional device writes or flushes"
        );
        // Open the retained image read-only after the session releases its handle.
        let cold = Filesystem::mount_lazy(Arc::new(FileDevice::open_path(released)?))?;
        anyhow::ensure!(
            cold.sb.feature_incompat & Incompat::RECOVER.bits() != 0 && !cold.sb.is_clean(),
            "failed flush did not retain the recovery marker"
        );
        let journal = jbd2::read_superblock(&cold)?.context("retained image lacks a journal")?;
        anyhow::ensure!(journal.is_clean(), "retained journal cursor is active");
        let evidence = format!(
            ",\"windows_error\":{},\"finish_refused\":true,\"cleanup_writes\":0,\"cleanup_flushes\":0,\"recover\":true,\"journal_sequence\":{},\"journal_cursor\":{}",
            flush.windows_error, journal.sequence, journal.start
        );
        (
            cold.stat_ino(inode)?,
            "host-flush-failed-before.json",
            evidence,
        )
    } else {
        let (_, attr) = probe.reopen(ALIAS.as_bytes())?;
        let finish = probe.finish();
        if let Some(trace) = &trace {
            let status = finish
                .as_ref()
                .err()
                .map_or(0, |_| STATUS_IO_DEVICE_ERROR.0);
            record(trace, format!("op=finish status=0x{:08x}", status as u32));
            save_native_trace(trace, released)?;
        }
        finish?;
        let sidecar = match mode {
            CopyMode::Native => "native-copy-before.json",
            CopyMode::External => "external-copy-before.json",
            _ => "host-copy-before.json",
        };
        (attr, sidecar, String::new())
    };
    anyhow::ensure!(
        (attr.mtime, attr.mtime_nsec) == COPY_MTIME,
        "probe modification time differs"
    );
    anyhow::ensure!(
        i128::from(attr.atime) * 1_000_000_000 + i128::from(attr.atime_nsec) == atime_ns,
        "probe access time changed"
    );
    fs::write(
        released.with_file_name(sidecar),
        format!("{{\"atime_ns\":{atime_ns}}}\n"),
    )?;
    println!(
        "{{\"inode\":{},\"generation\":{generation},\"sparse_size\":{COPY_SIZE},\"sparse_sectors\":0,\"size\":{COPY_SIZE},\"sectors\":16,\"writes\":0,\"flushes\":1{recovery}}}",
        inode.ino
    );
    Ok(())
}

fn save_native_trace(trace: &CopyTrace, released: &Path) -> io::Result<()> {
    let lines = trace.lock().unwrap_or_else(|error| error.into_inner());
    let stem = released.file_stem().unwrap().to_string_lossy();
    fs::write(
        released.with_file_name(format!("{stem}-trace.txt")),
        lines.join("\n") + "\n",
    )
}

fn serve_external(counts: &IoCounts, trace: &CopyTrace) -> Result<FlushObservation> {
    let mut input = io::stdin().lock();
    let mut command = String::new();
    let mut receive = || -> Result<String> {
        command.clear();
        anyhow::ensure!(
            input.read_line(&mut command)? != 0,
            "external client disconnected"
        );
        Ok(command.trim_end().to_owned())
    };
    let pid = std::process::id();
    record(trace, format!("op=mount_ready status=0x00000000 pid={pid}"));
    println!("casefold probe ready pid={pid}");
    io::stdout().flush()?;
    anyhow::ensure!(receive()? == "duplicate", "expected duplicate-copy request");
    let before_duplicate = device_counts(counts);
    record(trace, "op=CopyFileW win32=0".to_owned());
    record(
        trace,
        format!("op=duplicate_begin destination={ALIAS} fail_if_exists=true"),
    );
    println!("casefold probe duplicate ready");
    io::stdout().flush()?;

    let reply = receive()?;
    let code = match reply.as_str() {
        "flush 80" => ERROR_FILE_EXISTS.0,
        "flush 183" => ERROR_ALREADY_EXISTS.0,
        _ => anyhow::bail!("expected flush request after duplicate refusal"),
    };
    let before_flush = device_counts(counts);
    anyhow::ensure!(
        before_flush == before_duplicate,
        "external duplicate caused writes or flushes"
    );
    record(
        trace,
        format!("op=duplicate_end win32={code} writes=0 flushes=0 failed_flushes=0"),
    );
    println!("casefold probe flush ready");
    io::stdout().flush()?;

    anyhow::ensure!(receive()? == "release", "expected explicit release request");
    let after = device_counts(counts);
    let [writes, flushes, failed] = before_flush;
    anyhow::ensure!(
        after == [writes, flushes + 1, failed],
        "external client did not cause exactly one backing flush and zero writes"
    );
    record(
        trace,
        "op=release_requested status=0x00000000 writes=0 flushes=1".to_owned(),
    );
    Ok(FlushObservation {
        after,
        windows_error: 0,
    })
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
            directory.metadata()?.is_dir(),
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

fn copy_through_windows(counts: &IoCounts, mode: FlushMode) -> Result<FlushObservation> {
    let parent = Path::new("X:\\fold_small");
    let created = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(parent.join(STORED))
        .context("create probe through WinFsp")?;
    anyhow::ensure!(
        created.metadata()?.len() == 0,
        "new probe file is not empty"
    );
    drop(created);
    let mut reopened = OpenOptions::new()
        .read(true)
        .write(true)
        .open(parent.join(ALIAS))
        .context("reopen case alias through WinFsp")?;
    reopened
        .set_len(COPY_SIZE)
        .context("resize probe through WinFsp")?;
    anyhow::ensure!(
        reopened.metadata()?.len() == COPY_SIZE,
        "Windows reported the wrong grown size"
    );
    reopened
        .write_all(&copy_payload())
        .context("write probe through WinFsp")?;
    let modified = UNIX_EPOCH + Duration::new(COPY_MTIME.0 as u64, COPY_MTIME.1);
    reopened
        .set_times(FileTimes::new().set_modified(modified))
        .context("set modification time through WinFsp")?;
    anyhow::ensure!(
        reopened.metadata()?.modified()? == modified,
        "Windows reported the wrong modification time"
    );
    flush_windows(&reopened, counts, mode)
}

fn native_source(path: &Path, payload: &[u8], modified: SystemTime) -> Result<U16CString> {
    let mut input = OpenOptions::new().write(true).create_new(true).open(path)?;
    input.write_all(payload)?;
    input.set_times(
        FileTimes::new()
            .set_accessed(modified)
            .set_modified(modified),
    )?;
    input.sync_all()?;
    drop(input);
    anyhow::ensure!(
        fs::metadata(path)?.modified()? == modified,
        "unexpected source modification time"
    );
    Ok(U16CString::from_os_str(path)?)
}

fn copy_native(
    counts: &IoCounts,
    released: &Path,
    trace: Option<&CopyTrace>,
) -> Result<FlushObservation> {
    let parent = Path::new("X:\\fold_small");
    let modified = UNIX_EPOCH + Duration::new(COPY_MTIME.0 as u64, COPY_MTIME.1);
    let payload = copy_payload();
    let source = native_source(
        &released.with_file_name("native-copy-source.bin"),
        &payload,
        modified,
    )?;
    let duplicate_payload: Vec<_> = payload.into_iter().map(|byte| byte ^ 0xff).collect();
    let duplicate = native_source(
        &released.with_file_name("native-copy-duplicate-source.bin"),
        &duplicate_payload,
        modified + Duration::from_secs(1),
    )?;
    let destination = U16CString::from_os_str(&parent.join(STORED))?;
    // The two paths are NUL-terminated and remain live until CopyFileW returns.
    let copied = unsafe { CopyFileW(source.as_ptr(), destination.as_ptr(), 1) };
    if copied == 0 {
        let error = io::Error::last_os_error();
        if let Some(trace) = trace {
            record(
                trace,
                format!(
                    "op=CopyFileW win32={}",
                    error.raw_os_error().unwrap_or_default()
                ),
            );
        }
        return Err(error).context("CopyFileW to the private WinFsp drive");
    }
    if let Some(trace) = trace {
        record(trace, "op=CopyFileW win32=0".to_owned());
    }
    check_native_duplicate(counts, &duplicate, &parent.join(ALIAS), trace)?;
    let reopened = OpenOptions::new()
        .read(true)
        .write(true)
        .open(parent.join(ALIAS))
        .context("reopen the native copy through its case alias")?;
    let metadata = reopened.metadata()?;
    anyhow::ensure!(
        metadata.len() == COPY_SIZE && metadata.modified()? == modified,
        "native copy size or modification time differs"
    );
    flush_windows(&reopened, counts, FlushMode::Succeed)
}

fn check_native_duplicate(
    counts: &IoCounts,
    source: &U16CString,
    alias: &Path,
    trace: Option<&CopyTrace>,
) -> Result<()> {
    let destination = U16CString::from_os_str(alias)?;
    let [writes, flushes, failed] = device_counts(counts);
    if let Some(trace) = trace {
        record(
            trace,
            format!("op=duplicate_begin destination={ALIAS} fail_if_exists=true"),
        );
    }
    // The two paths are NUL-terminated and remain live until CopyFileW returns.
    let copied = unsafe { CopyFileW(source.as_ptr(), destination.as_ptr(), 1) };
    let code = if copied == 0 {
        io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or_default() as u32
    } else {
        0
    };
    let [after_writes, after_flushes, after_failed] = device_counts(counts);
    if let Some(trace) = trace {
        record(
            trace,
            format!(
                "op=duplicate_end win32={code} writes={} flushes={} failed_flushes={}",
                after_writes - writes,
                after_flushes - flushes,
                after_failed - failed
            ),
        );
    }
    anyhow::ensure!(
        code == ERROR_FILE_EXISTS.0 || code == ERROR_ALREADY_EXISTS.0,
        "CopyFileW with fail-if-exists on {ALIAS} returned Win32 {code}"
    );
    anyhow::ensure!(
        [after_writes, after_flushes, after_failed] == [writes, flushes, failed],
        "duplicate CopyFileW caused device writes or flushes"
    );
    Ok(())
}

fn flush_windows(file: &File, counts: &IoCounts, mode: FlushMode) -> Result<FlushObservation> {
    let [writes, flushes, failed] = device_counts(counts);
    let windows_error = match mode {
        FlushMode::Succeed => {
            file.sync_all().context("flush probe through WinFsp")?;
            0
        }
        FlushMode::Fail => {
            counts.fail_next_flush.store(true, Relaxed);
            let error = file
                .sync_all()
                .err()
                .context("Windows flush succeeded despite the injected error")?;
            anyhow::ensure!(
                error.raw_os_error() == Some(ERROR_IO_DEVICE.0 as i32),
                "Windows flush did not report ERROR_IO_DEVICE: {error}"
            );
            ERROR_IO_DEVICE.0 as i32
        }
    };
    let after = device_counts(counts);
    anyhow::ensure!(
        after
            == [
                writes,
                flushes + 1,
                failed + usize::from(matches!(mode, FlushMode::Fail))
            ],
        "WinFsp file flush did not perform exactly one device flush and zero writes"
    );
    Ok(FlushObservation {
        after,
        windows_error,
    })
}
