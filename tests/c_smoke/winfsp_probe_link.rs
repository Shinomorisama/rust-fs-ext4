//! Private probe linked into the pinned adapter in the Windows test job.

use fs_ext4::capi::fs_ext4_blockdev_cfg_t;
use fs_ext4::fs::{WinFspCopyProbe, WinFspProbeFile};
use fs_ext4::inode::Inode;
use fs_ext4::{Error, InodeRef, Result};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::hint::black_box;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

#[cfg(windows)]
#[path = "winfsp_probe_host.rs"]
mod host;

type Probe = WinFspCopyProbe<Image>;
type Opened = (WinFspProbeFile, Inode);

pub(crate) fn check_signatures() {
    let mount: unsafe fn(Box<Image>, fs_ext4_blockdev_cfg_t) -> Result<Probe> = Probe::mount;
    let create: fn(&mut Probe) -> Result<Opened> = Probe::create;
    let reopen: fn(&Probe, &[u8]) -> Result<Opened> = Probe::reopen;
    let inode: fn(&WinFspProbeFile) -> InodeRef = WinFspProbeFile::inode;
    let stat: fn(&Probe, &WinFspProbeFile) -> Result<Inode> = Probe::stat;
    let stat_directory: fn(&Probe, &[u8]) -> Result<(InodeRef, Inode)> = Probe::stat_directory;
    let resize: fn(&Probe, &WinFspProbeFile, u64) -> Result<Inode> = Probe::resize_empty;
    let write: fn(&Probe, &WinFspProbeFile, &[u8]) -> Result<Inode> = Probe::write_sparse;
    let set_mtime: fn(&Probe, &WinFspProbeFile, i64, u32) -> Result<Inode> = Probe::set_mtime;
    let flush: fn(&Probe) -> Result<()> = Probe::flush;
    let finish: fn(Probe) -> Result<()> = Probe::finish;

    // Keep the function references in the executable without opening an image.
    black_box((
        mount,
        create,
        reopen,
        inode,
        stat,
        stat_directory,
        resize,
        write,
        set_mtime,
        flush,
        finish,
    ));
}

const IMAGE_SIZE: u64 = 64 * 1024 * 1024;
const COPY_SIZE: u64 = 5123;
const COPY_MTIME: (i64, u32) = (1_700_000_123, 456_789_100);

fn copy_payload() -> Vec<u8> {
    (0..COPY_SIZE).map(|i| ((i * 29 + 7) % 256) as u8).collect()
}

#[derive(Default)]
struct IoCounts {
    writes: AtomicUsize,
    flushes: AtomicUsize,
    fail_next_flush: AtomicBool,
    failed_flushes: AtomicUsize,
}

struct Image {
    file: Mutex<File>,
    counts: Arc<IoCounts>,
}

impl Image {
    fn with_file(&self, operation: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
        let mut file = self
            .file
            .lock()
            .map_err(|_| io::Error::other("image lock poisoned"))?;
        operation(&mut file)
    }

    fn transfer(
        &self,
        offset: u64,
        length: u64,
        operation: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> i32 {
        if offset
            .checked_add(length)
            .is_none_or(|end| end > IMAGE_SIZE)
        {
            return 1;
        }
        i32::from(
            self.with_file(|file| {
                file.seek(SeekFrom::Start(offset))?;
                operation(file)
            })
            .is_err(),
        )
    }
}

unsafe extern "C" fn read(ctx: *mut c_void, buf: *mut c_void, offset: u64, len: u64) -> i32 {
    // The probe owns the context and supplies a valid buffer for each callback.
    let image = unsafe { &*ctx.cast::<Image>() };
    image.transfer(offset, len, |file| {
        file.read_exact(unsafe { std::slice::from_raw_parts_mut(buf.cast(), len as usize) })
    })
}

unsafe extern "C" fn write(ctx: *mut c_void, buf: *const c_void, offset: u64, len: u64) -> i32 {
    let image = unsafe { &*ctx.cast::<Image>() };
    image.counts.writes.fetch_add(1, Relaxed);
    image.transfer(offset, len, |file| {
        file.write_all(unsafe { std::slice::from_raw_parts(buf.cast(), len as usize) })
    })
}

unsafe extern "C" fn flush(ctx: *mut c_void) -> i32 {
    let image = unsafe { &*ctx.cast::<Image>() };
    image.counts.flushes.fetch_add(1, Relaxed);
    if image.counts.fail_next_flush.swap(false, Relaxed) {
        image.counts.failed_flushes.fetch_add(1, Relaxed);
        return 1;
    }
    i32::from(image.with_file(|file| file.sync_all()).is_err())
}

enum Mode {
    OpenRelease,
    CreateReopen,
    WritePayload,
    TimestampedCopy,
    #[cfg(windows)]
    HostLifecycle,
    #[cfg(windows)]
    HostCopy,
    #[cfg(windows)]
    HostFlushFailure,
    #[cfg(windows)]
    NativeCopy,
    #[cfg(windows)]
    ExternalCopy,
}

pub(crate) fn run_if_requested() -> anyhow::Result<bool> {
    let mut args = std::env::args_os().skip(1);
    let mode = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--casefold-probe-open-release") => Mode::OpenRelease,
        Some("--casefold-probe-create-reopen") => Mode::CreateReopen,
        Some("--casefold-probe-write-payload") => Mode::WritePayload,
        Some("--casefold-probe-timestamp-flush") => Mode::TimestampedCopy,
        #[cfg(windows)]
        Some("--casefold-probe-host-lifecycle") => Mode::HostLifecycle,
        #[cfg(windows)]
        Some("--casefold-probe-host-copy") => Mode::HostCopy,
        #[cfg(windows)]
        Some("--casefold-probe-host-flush-failure") => Mode::HostFlushFailure,
        #[cfg(windows)]
        Some("--casefold-probe-native-copy") => Mode::NativeCopy,
        #[cfg(windows)]
        Some("--casefold-probe-external-copy") => Mode::ExternalCopy,
        _ => return Ok(false),
    };
    anyhow::ensure!(args.next().is_none(), "the probe takes no image path");

    let root = PathBuf::from(
        std::env::var_os("RUNNER_TEMP")
            .ok_or_else(|| anyhow::anyhow!("missing runner temp directory"))?,
    );
    let fixture = root.join("winfsp-probe-fixture").join("fixture.img");
    let output = match mode {
        Mode::OpenRelease => "released.img",
        Mode::CreateReopen => "driver-probe-reopen.img",
        Mode::WritePayload => "driver-copy-content.img",
        Mode::TimestampedCopy => "driver-copy-timestamp.img",
        #[cfg(windows)]
        Mode::HostLifecycle => "host-released.img",
        #[cfg(windows)]
        Mode::HostCopy => "host-copy.img",
        #[cfg(windows)]
        Mode::HostFlushFailure => "host-flush-failed.img",
        #[cfg(windows)]
        Mode::NativeCopy => "native-copy.img",
        #[cfg(windows)]
        Mode::ExternalCopy => "external-copy.img",
    };
    let released = root.join("winfsp-probe-build").join(output);
    let metadata = fs::symlink_metadata(&fixture)?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() == IMAGE_SIZE,
        "expected a regular 64 MiB Linux fixture"
    );
    let original = fs::read(&fixture)?;
    anyhow::ensure!(original.len() as u64 == IMAGE_SIZE, "fixture size changed");

    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    let mut file = options.open(&released)?;
    file.write_all(&original)?;
    file.sync_all()?;

    let cfg = fs_ext4_blockdev_cfg_t {
        context: std::ptr::null_mut(),
        size_bytes: IMAGE_SIZE,
        block_size: 0,
        read: Some(read),
        write: Some(write),
        flush: Some(flush),
    };
    // The new file is owned by the synchronized callback context through finish.
    let counts = Arc::new(IoCounts::default());
    let image = Box::new(Image {
        file: Mutex::new(file),
        counts: Arc::clone(&counts),
    });
    let mut probe = unsafe { Probe::mount(image, cfg) }?;
    #[cfg(windows)]
    anyhow::ensure!(
        matches!(File::open(&released), Err(error) if error.raw_os_error() == Some(32)),
        "the mounted image did not refuse a second handle with a sharing violation"
    );
    anyhow::ensure!(
        matches!(probe.reopen(b"copy-probe.bin"), Err(Error::NotFound)),
        "expected the pre-create probe session"
    );
    #[cfg(windows)]
    if matches!(mode, Mode::HostLifecycle) {
        let fixture_superblock = fs_ext4::Superblock::parse(original[1024..2048].to_vec())?;
        host::check_lifecycle(probe, &fixture_superblock)?.finish()?;
        anyhow::ensure!(
            fs::read(&released)? == original,
            "host-released image differs from the Linux fixture"
        );
        println!("Private WinFsp host released X: and all {IMAGE_SIZE} bytes unchanged");
        return Ok(true);
    }
    #[cfg(windows)]
    if matches!(
        mode,
        Mode::HostCopy | Mode::HostFlushFailure | Mode::NativeCopy | Mode::ExternalCopy
    ) {
        let fixture_superblock = fs_ext4::Superblock::parse(original[1024..2048].to_vec())?;
        let copy_mode = match mode {
            Mode::HostCopy => host::CopyMode::Scripted,
            Mode::HostFlushFailure => host::CopyMode::FailedFlush,
            Mode::NativeCopy => host::CopyMode::Native,
            Mode::ExternalCopy => host::CopyMode::External,
            _ => unreachable!(),
        };
        host::check_copy(probe, &fixture_superblock, &counts, &released, copy_mode)?;
        return Ok(true);
    }
    if matches!(mode, Mode::OpenRelease) {
        probe.finish()?;
        anyhow::ensure!(
            fs::read(&released)? == original,
            "released image differs from the Linux fixture"
        );
        println!("Probe finished and released all {IMAGE_SIZE} bytes unchanged");
        return Ok(true);
    }

    let (file, created) = probe.create()?;
    let expected = file.inode();
    drop(file);
    let (reopened, attr) = probe.reopen(b"copy-probe.bin")?;
    anyhow::ensure!(
        reopened.inode() == expected
            && expected.generation == Some(created.generation)
            && attr.generation == created.generation,
        "alternate spelling changed the inode or generation"
    );
    anyhow::ensure!(
        attr.is_file()
            && (attr.mode & 0o777, attr.size, attr.blocks, attr.links_count) == (0o644, 0, 0, 1),
        "reopened probe is not the expected empty regular file"
    );

    if matches!(mode, Mode::WritePayload | Mode::TimestampedCopy) {
        let size = COPY_SIZE;
        let grown = probe.resize_empty(&reopened, size)?;
        anyhow::ensure!(
            (grown.size, grown.blocks, grown.generation) == (size, 0, attr.generation)
                && grown.block == attr.block,
            "resize changed the sparse file mapping or generation"
        );
        let payload = copy_payload();
        let written = probe.write_sparse(&reopened, &payload)?;
        anyhow::ensure!(
            (written.size, written.blocks, written.generation) == (size, 16, attr.generation),
            "write changed the generation, size or expected allocation"
        );
        if matches!(mode, Mode::TimestampedCopy) {
            let (seconds, nanos) = COPY_MTIME;
            let updated = probe.set_mtime(&reopened, seconds, nanos)?;
            anyhow::ensure!(
                (updated.mtime, updated.mtime_nsec) == (seconds, nanos)
                    && (updated.atime, updated.atime_nsec) == (written.atime, written.atime_nsec),
                "timestamp update did not set modification time and preserve access time"
            );
            anyhow::ensure!(
                (updated.size, updated.blocks, updated.generation)
                    == (written.size, written.blocks, written.generation)
                    && updated.block == written.block,
                "timestamp update changed the file mapping or generation"
            );
            let writes_before = counts.writes.load(Relaxed);
            let flushes_before = counts.flushes.load(Relaxed);
            probe.flush()?;
            let writes = counts.writes.load(Relaxed) - writes_before;
            let flushes = counts.flushes.load(Relaxed) - flushes_before;
            anyhow::ensure!(
                (writes, flushes) == (0, 1),
                "unexpected device I/O during explicit flush"
            );

            let atime_ns =
                i128::from(written.atime) * 1_000_000_000 + i128::from(written.atime_nsec);
            fs::write(
                released.with_file_name("driver-copy-timestamp-before.json"),
                format!("{{\"atime_ns\":{atime_ns}}}\n"),
            )?;
            fs::write(
                released.with_file_name("timestamp-flush.json"),
                format!("{{\"writes\":{writes},\"flushes\":{flushes}}}\n"),
            )?;
        }
        probe.finish()?;
        println!(
            "{{\"inode\":{},\"generation\":{},\"sparse_size\":{},\"sparse_sectors\":{},\"size\":{},\"sectors\":{}}}",
            expected.ino, written.generation, grown.size, grown.blocks, written.size, written.blocks
        );
    } else {
        probe.finish()?;
        println!(
            "{{\"inode\":{},\"generation\":{}}}",
            expected.ino, attr.generation
        );
    }
    Ok(true)
}
