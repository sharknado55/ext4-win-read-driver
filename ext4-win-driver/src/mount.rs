//! Filesystem mount handle and (with the `mount` feature) WinFsp adapter.
//!
//! READ-ONLY BUILD. The device is opened without write access, the ext4
//! library is given no write callback, and the WinFsp adapter implements no
//! mutating operation, so there is no code path that can change the disk. A
//! journal that needs replaying is replayed in memory by the library.
//!
//! `Mount` is a thin RAII wrapper around the `fs_ext4_*` C ABI. Every mount
//! reads through a `SliceCtx` covering the whole device or one partition.

use anyhow::{anyhow, bail, Context, Result};
use fs_ext4::capi::*;
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::path::Path;
use std::sync::Arc;

use crate::MountArgs;
use winfsp_fs_skeleton::device::{BlockSource, FileSource};
use winfsp_fs_skeleton::partition;

/// The region of the image a mount reads: the whole device, or one
/// partition slice of it.
struct Region {
    src: Arc<dyn BlockSource>,
    base: u64,
    len: u64,
    /// The partition kind for error messages (`"whole device"` when the
    /// whole image is the region).
    kind: String,
}

/// Open `image` read-only and resolve the region `part` selects.
///
/// `None` and `Some(0)` both mean the whole device — the watcher service
/// passes `--part` unconditionally through its fixed launcher template and
/// uses 0 for "no partition table".
fn region(image: &Path, part: Option<usize>) -> Result<Region> {
    let src: Arc<dyn BlockSource> = Arc::new(FileSource::open(image)?);
    match part {
        None | Some(0) => {
            let len = src.size();
            Ok(Region {
                src,
                base: 0,
                len,
                kind: "whole device".to_owned(),
            })
        }
        Some(n) => {
            let parts = partition::list_from_source(src.as_ref())
                .with_context(|| format!("listing partitions in {image:?}"))?;
            if parts.is_empty() {
                bail!("no partitions found in {image:?}");
            }
            if n > parts.len() {
                bail!("--part {n} out of range (1..={})", parts.len());
            }
            let p = &parts[n - 1];
            let (base, len) = p
                .byte_range()
                .ok_or_else(|| anyhow!("partition geometry overflows u64"))?;
            let end = base + len;
            if end > src.size() {
                bail!(
                    "partition {n} extends past device end: {end} > {} bytes",
                    src.size()
                );
            }
            let kind = p.kind.clone();
            Ok(Region {
                src,
                base,
                len,
                kind,
            })
        }
    }
}

/// RAII handle around `*mut fs_ext4_fs_t`.
///
/// On drop:
///   1. unmount the fs (issues final reads, must run before context drop)
///   2. reclaim the boxed callback context (if any) leaked into the C ABI
///
/// `pub(crate)` because the CLI command implementations reach in for the
/// raw fs pointer; the WinFsp adapter does the same.
pub struct Mount {
    pub(crate) fs: *mut fs_ext4_fs_t,
    /// The boxed read context handed to `fs_ext4_mount_with_callbacks`.
    /// Owned here.
    cb_ctx: Option<*mut SliceCtx>,
}

// `*mut fs_ext4_fs_t` is opaque to us and the underlying `Filesystem` is
// internally synchronized, so it's safe to share across threads.
unsafe impl Send for Mount {}
unsafe impl Sync for Mount {}

impl Mount {
    /// Mount `mt` read-only. `--part 0` means "no partition" (same as
    /// omitting the flag): the ExtFsWatcher service passes `--part`
    /// unconditionally through the fixed WinFsp.Launcher CommandLine.
    pub fn open(mt: &MountArgs) -> Result<Self> {
        let image = &mt.image;
        let Region {
            src,
            base,
            len,
            kind,
        } = region(image, mt.part)?;

        let raw = Box::into_raw(Box::new(SliceCtx { src, base, len }));
        let cfg = fs_ext4_blockdev_cfg_t {
            read: Some(slice_read_cb),
            context: raw as *mut c_void,
            size_bytes: len,
            // 0 = let the driver discover from the superblock.
            block_size: 0,
            write: None,
            flush: None,
        };
        let fs = unsafe { fs_ext4_mount_with_callbacks(&cfg) };
        if fs.is_null() {
            unsafe { drop(Box::from_raw(raw)) };
            let whole = matches!(mt.part, None | Some(0));
            let hint = match partition::list(image) {
                Ok(parts) if whole && !parts.is_empty() => {
                    "\nhint: this looks like a partitioned device. \
                     List it with `ext4 parts`, then pass --part N"
                }
                _ => "",
            };
            bail!(
                "mount {image:?} ({kind}) failed: {}{hint}",
                crate::cmd::last_err()
            );
        }
        Ok(Self {
            fs,
            cb_ctx: Some(raw),
        })
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if !self.fs.is_null() {
            unsafe { fs_ext4_umount(self.fs) };
            self.fs = std::ptr::null_mut();
        }
        if let Some(raw) = self.cb_ctx.take() {
            unsafe { drop(Box::from_raw(raw)) };
        }
    }
}

// ---------------------------------------------------------------------------
// Slice (partition-shimmed) callback context
// ---------------------------------------------------------------------------

struct SliceCtx {
    src: Arc<dyn BlockSource>,
    base: u64,
    len: u64,
}

extern "C" fn slice_read_cb(ctx: *mut c_void, buf: *mut c_void, offset: u64, length: u64) -> c_int {
    if ctx.is_null() || buf.is_null() {
        return -1;
    }
    let ctx = unsafe { &*(ctx as *const SliceCtx) };
    let Some(end) = offset.checked_add(length) else {
        return -1;
    };
    if end > ctx.len {
        return -1;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, length as usize) };
    if ctx.src.read_at(ctx.base + offset, slice).is_err() {
        return -1;
    }
    0
}

// ---------------------------------------------------------------------------
// WinFsp adapter (feature = "mount", windows only)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Stat and directory listing through the C ABI. Outside the WinFsp adapter
// so they are tested on every host; the adapter calls them, and nothing
// else does yet, hence the dead-code allows off Windows.
// ---------------------------------------------------------------------------

/// `ENOENT`, as the C ABI reports it.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
pub(crate) const ENOENT: c_int = 2;

/// How many symlinks [`stat_resolved`] follows before it gives up.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
const MAX_SYMLINK_HOPS: usize = 8;

/// Stat `unix_path` through the C ABI, following symlinks up to 8 levels
/// deep. Returns the resolved path and its attributes.
///
/// # Errors
///
/// The errno the C ABI reports, or `ENOENT` for a symlink whose target
/// cannot be read or does not resolve within 8 levels.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
pub(crate) fn stat_resolved(
    fs: *mut fs_ext4_fs_t,
    unix_path: &str,
) -> std::result::Result<(String, fs_ext4_attr_t), c_int> {
    let mut current = unix_path.to_owned();
    for _ in 0..MAX_SYMLINK_HOPS {
        let cp = CString::new(current.as_str()).map_err(|_| ENOENT)?;
        let mut attr: fs_ext4_attr_t = unsafe { std::mem::zeroed() };
        let r = unsafe { fs_ext4_stat(fs, cp.as_ptr(), &mut attr) };
        if r != 0 {
            return Err(fs_ext4_last_errno());
        }
        if !matches!(attr.file_type, fs_ext4_file_type_t::Symlink) {
            return Ok((current, attr));
        }
        // Symlink: read target (null-terminated); resolve relative to link's parent.
        let mut buf = vec![0u8; 4096];
        let r = unsafe { fs_ext4_readlink(fs, cp.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if r < 0 {
            return Err(ENOENT);
        }
        let target = std::str::from_utf8(&buf[..r as usize])
            .unwrap_or("")
            .to_owned();
        if target.starts_with('/') {
            current = target;
        } else {
            let parent = current.rfind('/').map(|i| &current[..i]).unwrap_or("/");
            current = format!("{}/{}", parent.trim_end_matches('/'), target);
        }
    }
    Err(ENOENT)
}

/// Characters ext4 allows in a name and Windows does not.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
fn is_reserved(c: char) -> bool {
    matches!(c, '\u{1}'..='\u{1f}' | '"' | '*' | ':' | '<' | '>' | '?' | '\\' | '|')
}

/// The name Windows is shown for the ext4 name `name`.
///
/// A reserved character `c` becomes U+F000 + c, the mapping WSL and Cygwin
/// use, and so does a trailing dot or space, which Win32 strips. Without
/// this such a file is listed and cannot be opened, and a name holding a
/// backslash reads as a path: `..\x` could steer a copy tool elsewhere.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
pub(crate) fn name_to_windows(name: &str) -> String {
    if name == "." || name == ".." {
        return name.to_owned();
    }
    let last = name.chars().count().saturating_sub(1);
    let map = |(i, c): (usize, char)| {
        if is_reserved(c) || (i == last && matches!(c, '.' | ' ')) {
            char::from_u32(0xF000 + c as u32).unwrap_or(c)
        } else {
            c
        }
    };
    name.chars().enumerate().map(map).collect()
}

/// The ext4 name behind `name`, a single component Windows asked for: the
/// inverse of [`name_to_windows`].
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
pub(crate) fn name_from_windows(name: &str) -> String {
    let unmap = |c: char| match (c as u32).checked_sub(0xF000).and_then(char::from_u32) {
        Some(o) if is_reserved(o) || matches!(o, '.' | ' ') => o,
        _ => c,
    };
    name.chars().map(unmap).collect()
}

/// A C ABI directory iterator, closed when dropped so every way out of
/// [`walk_dir`] closes it.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
struct DirIter(*mut fs_ext4_dir_iter_t);

impl Drop for DirIter {
    fn drop(&mut self) {
        unsafe { fs_ext4_dir_close(self.0) };
    }
}

/// The path the entry `name` of the directory at `parent_path` names:
/// `.` is the directory itself and `..` its parent.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
fn entry_path(parent_path: &str, name: &str) -> String {
    match name {
        "." => parent_path.to_owned(),
        ".." => match parent_path.rfind('/') {
            Some(idx) if idx > 0 => parent_path[..idx].to_owned(),
            _ => "/".to_owned(),
        },
        _ if parent_path == "/" => format!("/{name}"),
        _ => format!("{parent_path}/{name}"),
    }
}

/// List the directory at `parent_path` the way the WinFsp
/// `read_directory` callback does: every entry in on-disk order with its
/// attributes (a symlink's are its target's), `.` and `..` included, and
/// names that are not UTF-8 left out.
///
/// Entries up to and including `resume_after` are passed over, which is
/// how WinFsp resumes a listing. `emit` is handed each entry after that,
/// and returns `false` to stop when its buffer is full.
///
/// A symlink whose target does not resolve is left out, as it always
/// was: `stat_resolved` reports it as `ENOENT`.
///
/// # Errors
///
/// The errno of a directory that cannot be opened, or of an entry that
/// cannot be stat'ed for any other reason. Leaving such an entry out
/// would show Windows a short or an empty folder, and a user cannot tell
/// that from a correct one: it looks like the files are gone.
#[cfg_attr(not(all(windows, feature = "mount")), allow(dead_code))]
pub(crate) fn walk_dir(
    fs: *mut fs_ext4_fs_t,
    parent_path: &str,
    resume_after: Option<&str>,
    mut emit: impl FnMut(&str, &fs_ext4_attr_t) -> bool,
) -> std::result::Result<(), c_int> {
    let cp = CString::new(parent_path).map_err(|_| ENOENT)?;
    let iter = unsafe { fs_ext4_dir_open(fs, cp.as_ptr()) };
    if iter.is_null() {
        return Err(fs_ext4_last_errno());
    }
    let iter = DirIter(iter);
    let mut started = resume_after.is_none();
    loop {
        let e = unsafe { fs_ext4_dir_next(iter.0) };
        if e.is_null() {
            break;
        }
        let entry = unsafe { &*e };
        let name_bytes: Vec<u8> = entry.name[..entry.name_len as usize]
            .iter()
            .map(|b| *b as u8)
            .collect();
        let Ok(name) = std::str::from_utf8(&name_bytes) else {
            continue;
        };
        if !started {
            started = Some(name) == resume_after;
            continue;
        }
        let attr = match stat_resolved(fs, &entry_path(parent_path, name)) {
            Ok((_, attr)) => attr,
            Err(ENOENT) => continue,
            Err(errno) => return Err(errno),
        };
        if !emit(name, &attr) {
            break;
        }
    }
    Ok(())
}

#[cfg(all(windows, feature = "mount"))]
mod winfsp_adapter {
    //! Glue between WinFsp's `FileSystemContext` and the `fs_ext4_*` C ABI.
    //!
    //! Only read-side methods are implemented. Mutating callbacks keep the
    //! trait's default, which is an error, and the volume is flagged
    //! read-only so WinFsp refuses writes before dispatching them.
    //!
    //! Path conversions: WinFsp gives backslash-separated UTF-16 paths
    //! (`\foo\bar`); the ext4 C ABI wants slash-separated UTF-8
    //! (`/foo/bar`). Done in [`winpath_to_unix`].
    //!
    //! Time conversions: ext4 stores 32-bit unix epoch seconds; Windows
    //! FILETIME is 100-ns intervals since 1601-01-01. The constant offset
    //! is 11644473600 seconds.

    use anyhow::{anyhow, Context, Result};
    use fs_ext4::capi::*;
    use std::ffi::{c_void, CString};
    use std::sync::Mutex;
    use widestring::U16CStr;
    use windows::Win32::Foundation::{
        STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
        STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY, STATUS_FILE_TOO_LARGE,
        STATUS_INSUFFICIENT_RESOURCES, STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_PARAMETER,
        STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED, STATUS_NAME_TOO_LONG,
        STATUS_NOT_A_DIRECTORY, STATUS_NOT_IMPLEMENTED, STATUS_NOT_SUPPORTED,
        STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
    };
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY};
    use winfsp::filesystem::{
        DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo, VolumeInfo, WideNameInfo,
    };
    use winfsp::host::DebugMode;
    // The locking strategy is a TYPE PARAMETER on FileSystemHost in
    // 0.13.0, not a field on FileSystemParams -- that is the change that
    // "move guard strategy into types to prevent potential send/sync
    // soundness issues" made, and the reason it is a parameter is that
    // Fine requires the context to be Sync while Coarse only needs Send.
    // Leaving it inferred picks FineGuard, which is what this driver was
    // asking for explicitly.
    use winfsp::host::{FileSystemHost, FileSystemParams, FineGuard, VolumeParams};
    use winfsp::Result as FspResult;
    use winfsp_sys::FILE_ACCESS_RIGHTS;

    use crate::cmd::last_err;
    use crate::mount::{name_from_windows, name_to_windows, Mount};

    // The Unix-to-FILETIME conversion lives in winfsp-fs-skeleton, not
    // here. This module had two copies of it, both taking `u32`
    // seconds; the erofs and xfs drivers had a third and a fourth,
    // taking `u64`. Four implementations of one conversion at three
    // widths, and the widest still could not express a date before
    // 1970 -- even though FILETIME's epoch is 1601 and represents it
    // perfectly well.
    //
    // The shared one takes `i64`, which is what am-fs-ext4 0.5.0 now
    // reports, so these call sites need no casts.
    use winfsp_fs_skeleton::translate::unix_to_filetime;

    /// `\foo\bar` (UTF-16) → `/foo/bar` (UTF-8). The empty path becomes "/".
    fn winpath_to_unix(name: &U16CStr) -> Result<String> {
        let s = name.to_string().context("path is invalid UTF-16")?;
        if s.is_empty() {
            return Ok("/".into());
        }
        let parts: Vec<String> = s.split('\\').map(name_from_windows).collect();
        Ok(parts.join("/"))
    }

    /// Populate [`FileInfo`] from an `fs_ext4_attr_t`.
    fn populate_file_info(attr: &fs_ext4_attr_t, info: &mut FileInfo) {
        let is_dir = matches!(attr.file_type, fs_ext4_file_type_t::Dir);
        let mut attrs: u32 = if is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            0
        };
        // Map "no write bits in mode" → READONLY for cosmetic correctness
        // in Explorer. The whole volume is also flagged read-only at the
        // VolumeParams level.
        if (attr.mode & 0o222) == 0 {
            attrs |= FILE_ATTRIBUTE_READONLY.0;
        }
        info.file_attributes = attrs;
        info.reparse_tag = 0;
        info.file_size = attr.size;
        // Allocation size: round up to 4 KiB, fine for an RO surface.
        info.allocation_size = (attr.size + 4095) & !4095;
        // Use sub-second precision where available (crtime_nsec / mtime_nsec may
        // be 0 on old ext2/3 inodes; the fallback in fill_attr zeros the nsec fields).
        let ct = unix_to_filetime(attr.crtime, attr.crtime_nsec)
            .max(unix_to_filetime(attr.mtime, attr.mtime_nsec));
        info.creation_time = ct;
        info.last_access_time = unix_to_filetime(attr.atime, attr.atime_nsec);
        info.last_write_time = unix_to_filetime(attr.mtime, attr.mtime_nsec);
        info.change_time = unix_to_filetime(attr.ctime, attr.ctime_nsec);
        info.index_number = attr.inode as u64;
        info.hard_links = attr.link_count as u32;
        info.ea_size = 0;
    }

    /// Stat a path through the C ABI. Returns the resolved path and populated
    /// `attr`, following symlinks up to 8 levels deep. The walk itself is
    /// [`crate::mount::stat_resolved`], outside this module so it is tested
    /// on every host.
    fn stat_path_resolved(
        fs: *mut fs_ext4_fs_t,
        unix_path: &str,
    ) -> FspResult<(String, fs_ext4_attr_t)> {
        crate::mount::stat_resolved(fs, unix_path).map_err(|errno| errno_to_status(errno).into())
    }

    /// Stat a path through the C ABI. Returns the populated `attr` or a
    /// `FspError`-mappable error. Follows symlinks (up to 8 levels).
    fn stat_path(fs: *mut fs_ext4_fs_t, unix_path: &str) -> FspResult<fs_ext4_attr_t> {
        stat_path_resolved(fs, unix_path).map(|(_, attr)| attr)
    }

    /// Errno values use **macOS POSIX numbers** because that's what the
    /// fs_ext4 C ABI returns (see `fs_ext4::error::errno`). Linux and macOS
    /// agree on every code below 32; ENAMETOOLONG/ENOTSUP/ENOTEMPTY/ENOSYS
    /// are the divergence points and are spelled with their macOS values
    /// here.
    ///
    /// Also logs the C ABI's `last_error` string to stderr so the driver
    /// console shows the underlying reason (extent overlap, no contiguous
    /// run, checksum mismatch, …) — Windows-side status codes are too
    /// coarse to debug from on their own.
    fn errno_to_status(errno: i32) -> windows::Win32::Foundation::NTSTATUS {
        let status = match errno {
            2  /* ENOENT */       => STATUS_OBJECT_NAME_NOT_FOUND,
            5  /* EIO */          => STATUS_IO_DEVICE_ERROR,
            12 /* ENOMEM */       => STATUS_INSUFFICIENT_RESOURCES,
            13 /* EACCES */       => STATUS_ACCESS_DENIED,
            17 /* EEXIST */       => STATUS_OBJECT_NAME_COLLISION,
            20 /* ENOTDIR */      => STATUS_NOT_A_DIRECTORY,
            21 /* EISDIR */       => STATUS_FILE_IS_A_DIRECTORY,
            22 /* EINVAL */       => STATUS_INVALID_PARAMETER,
            27 /* EFBIG */        => STATUS_FILE_TOO_LARGE,
            28 /* ENOSPC */       => STATUS_DISK_FULL,
            30 /* EROFS */        => STATUS_MEDIA_WRITE_PROTECTED,
            45 /* ENOTSUP */      => STATUS_NOT_SUPPORTED,
            63 /* ENAMETOOLONG */ => STATUS_NAME_TOO_LONG,
            66 /* ENOTEMPTY */    => STATUS_DIRECTORY_NOT_EMPTY,
            78 /* ENOSYS */       => STATUS_NOT_IMPLEMENTED,
            _                     => STATUS_INVALID_DEVICE_REQUEST,
        };
        let msg = unsafe {
            let p = fs_ext4_last_error();
            if p.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        eprintln!(
            "ext4: capi error errno={errno} status={:#010x}: {msg}",
            status.0 as u32
        );
        status
    }

    /// Whether an open asks to change the file, so it is refused at once
    /// instead of when the first write fails.
    ///
    /// The bits are write/append data, write EA, delete child, write
    /// attributes, delete, write DAC and write owner. Full access is let
    /// through: it is what a MAXIMUM_ALLOWED open, which many readers use,
    /// is granted here. Nothing can be written through that handle either.
    fn asks_to_modify(granted: u32) -> bool {
        const MODIFY: u32 = 0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000;
        const ALL_ACCESS: u32 = 0x1F_01FF;
        granted & MODIFY != 0 && granted & ALL_ACCESS != ALL_ACCESS
    }

    /// Per-open file handle state.
    pub struct Ext4FileContext {
        /// Path at open time. WinFsp gives a `file_name` to `cleanup` for
        /// the deletion case so we don't strictly need this for delete,
        /// but it's how `read`, `write`, etc. address the file in the C
        /// ABI (which is path-keyed, not handle-keyed).
        pub unix_path: Mutex<String>,
        pub is_dir: bool,
        /// Cached size — used as a cheap fast path for reads beyond EOF.
        /// Refreshed by `get_file_info`. Stale-tolerant.
        pub size: Mutex<u64>,
        /// Cached when the open call comes in; refreshed on get_file_info.
        attr: Mutex<fs_ext4_attr_t>,
    }

    impl Ext4FileContext {
        fn unix_path(&self) -> String {
            self.unix_path.lock().unwrap().clone()
        }
    }

    /// Filesystem-wide context shared across all WinFsp callbacks.
    pub struct Ext4Context {
        mount: Mount,
        label: String,
        block_size: u64,
        total_blocks: u64,
        free_blocks: u64,
    }

    impl Ext4Context {
        pub fn new(mount: Mount) -> Result<Self> {
            let mut vi: fs_ext4_volume_info_t = unsafe { std::mem::zeroed() };
            let r = unsafe { fs_ext4_get_volume_info(mount.fs, &mut vi) };
            if r != 0 {
                return Err(anyhow!("fs_ext4_get_volume_info failed: {}", last_err()));
            }
            let label_bytes: Vec<u8> = vi
                .volume_name
                .iter()
                .take_while(|&&b| b != 0)
                .map(|&b| b as u8)
                .collect();
            let label = String::from_utf8_lossy(&label_bytes).into_owned();
            Ok(Self {
                mount,
                label,
                block_size: vi.block_size as u64,
                total_blocks: vi.total_blocks,
                free_blocks: vi.free_blocks,
            })
        }
    }

    impl FileSystemContext for Ext4Context {
        type FileContext = Ext4FileContext;

        fn get_security_by_name(
            &self,
            file_name: &U16CStr,
            _security_descriptor: Option<&mut [c_void]>,
            _resolve_reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
        ) -> FspResult<FileSecurity> {
            let unix_path = winpath_to_unix(file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
            let attr = stat_path(self.mount.fs, &unix_path)?;
            let is_dir = matches!(attr.file_type, fs_ext4_file_type_t::Dir);
            let mut attrs: u32 = if is_dir {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                0
            };
            if (attr.mode & 0o222) == 0 {
                attrs |= FILE_ATTRIBUTE_READONLY.0;
            }
            // RO surface — we don't write a real security descriptor.
            // WinFsp will synthesize a default-permissive one.
            Ok(FileSecurity {
                reparse: false,
                sz_security_descriptor: 0,
                attributes: attrs,
            })
        }

        fn open(
            &self,
            file_name: &U16CStr,
            _create_options: u32,
            granted_access: FILE_ACCESS_RIGHTS,
            file_info: &mut OpenFileInfo,
        ) -> FspResult<Self::FileContext> {
            if asks_to_modify(granted_access as u32) {
                return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
            }
            let initial_path =
                winpath_to_unix(file_name).map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
            // Follow symlinks so the context records the resolved path; reads and
            // writes then operate on the actual file inode, not the symlink inode.
            let (resolved_path, attr) = stat_path_resolved(self.mount.fs, &initial_path)?;
            populate_file_info(&attr, file_info.as_mut());
            Ok(Ext4FileContext {
                unix_path: Mutex::new(resolved_path),
                is_dir: matches!(attr.file_type, fs_ext4_file_type_t::Dir),
                size: Mutex::new(attr.size),
                attr: Mutex::new(attr),
            })
        }

        fn close(&self, _context: Self::FileContext) {
            // Nothing to release — `Ext4FileContext` is plain data.
        }

        fn get_file_info(
            &self,
            context: &Self::FileContext,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            let path = context.unix_path();
            let attr = stat_path(self.mount.fs, &path)?;
            populate_file_info(&attr, file_info);
            *context.size.lock().unwrap() = attr.size;
            *context.attr.lock().unwrap() = attr;
            Ok(())
        }

        fn read(
            &self,
            context: &Self::FileContext,
            buffer: &mut [u8],
            offset: u64,
        ) -> FspResult<u32> {
            if context.is_dir {
                return Err(STATUS_INVALID_DEVICE_REQUEST.into());
            }
            let cur_size = *context.size.lock().unwrap();
            if offset >= cur_size {
                return Err(STATUS_END_OF_FILE.into());
            }
            let path = context.unix_path();
            let cp = CString::new(path)
                .map_err(|_| windows::core::Error::from(STATUS_OBJECT_NAME_NOT_FOUND))?;
            let n = unsafe {
                fs_ext4_read_file(
                    self.mount.fs,
                    cp.as_ptr(),
                    buffer.as_mut_ptr() as *mut c_void,
                    offset,
                    buffer.len() as u64,
                )
            };
            if n < 0 {
                let errno = fs_ext4_last_errno();
                return Err(errno_to_status(errno).into());
            }
            Ok(n as u32)
        }

        fn read_directory(
            &self,
            context: &Self::FileContext,
            _pattern: Option<&U16CStr>,
            marker: DirMarker,
            buffer: &mut [u8],
        ) -> FspResult<u32> {
            if !context.is_dir {
                return Err(STATUS_NOT_A_DIRECTORY.into());
            }
            // Resume after `marker` if set: `walk_dir` passes over every
            // entry up to and including it.
            let resume_after = marker
                .inner_as_cstr()
                .map(|m| name_from_windows(&m.to_string_lossy()));
            let mut full = false;
            let mut cursor: u32 = 0;
            let mut dir_info: DirInfo<255> = DirInfo::new();
            crate::mount::walk_dir(
                self.mount.fs,
                &context.unix_path(),
                resume_after.as_deref(),
                |name, attr| {
                    dir_info.reset();
                    populate_file_info(attr, dir_info.file_info_mut());
                    if dir_info.set_name(name_to_windows(name)).is_err() {
                        return true;
                    }
                    full = !dir_info.append_to_buffer(buffer, &mut cursor);
                    !full
                },
            )
            .map_err(errno_to_status)?;
            // The end marker says the listing is complete. Writing it after a
            // full buffer made Windows stop at the first page and show a
            // large folder short, with no error.
            if !full {
                DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
            }
            Ok(cursor)
        }

        fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> FspResult<()> {
            out_volume_info.total_size = self.total_blocks * self.block_size;
            out_volume_info.free_size = self.free_blocks * self.block_size;
            let label = if self.label.is_empty() {
                "ext4"
            } else {
                self.label.as_str()
            };
            out_volume_info.set_volume_label(label);
            Ok(())
        }

        fn flush(
            &self,
            _context: Option<&Self::FileContext>,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            // Nothing is ever dirty on a read-only mount.
            if let Some(ctx) = _context {
                let path = ctx.unix_path();
                if let Ok(attr) = stat_path(self.mount.fs, &path) {
                    populate_file_info(&attr, file_info);
                    *ctx.attr.lock().unwrap() = attr;
                }
            }
            Ok(())
        }

        // Called by WinFsp for exact-filename directory queries (e.g.
        // FindFirstFile("Z:\some-name")) when pass_query_directory_filename
        // is set. Avoids the broken FSD pattern-matching path for non-wildcard
        // lookups that caused Remove-Item to fail via IsReparsePointLikeSymlink.
        fn get_dir_info_by_name(
            &self,
            context: &Self::FileContext,
            file_name: &U16CStr,
            out_dir_info: &mut DirInfo,
        ) -> FspResult<()> {
            let parent = context.unix_path();
            let shown = file_name.to_string_lossy();
            let name = name_from_windows(&shown);
            let child_path = if parent == "/" {
                format!("/{name}")
            } else {
                format!("{parent}/{name}")
            };
            let attr = stat_path(self.mount.fs, &child_path)?;
            populate_file_info(&attr, out_dir_info.file_info_mut());
            // WinFsp passes DirInfo through FspFileSystemAddDirInfo which copies raw bytes;
            // the filename must NOT include a null terminator in the Size field or the
            // kernel pattern match fails ("lost+found\0" != "lost+found").
            let name_wide: Vec<u16> = shown.encode_utf16().collect();
            out_dir_info
                .set_name_raw(name_wide.as_slice())
                .map_err(|_| windows::core::Error::from(STATUS_OBJECT_NAME_NOT_FOUND))?;
            Ok(())
        }
    }

    /// Load WinFsp's DLL from the install directory recorded in HKLM.
    ///
    /// `winfsp_init` asks for the DLL by bare name, which searches the
    /// current directory and PATH: it misses a normal install, and in a
    /// process running as SYSTEM it could pick up a planted DLL. Once the
    /// real one is loaded by full path, the bare name resolves to it.
    fn load_winfsp() -> Result<()> {
        use windows_sys::Win32::System::LibraryLoader::{
            LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        use windows_sys::Win32::System::Registry::{
            RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
        };

        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
        let mut buf = [0u16; 1024];
        let mut size = std::mem::size_of_val(&buf) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                wide("SOFTWARE\\WinFsp").as_ptr(),
                wide("InstallDir").as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6432KEY,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if rc != 0 {
            return Err(anyhow!("WinFsp is not installed (registry error {rc})"));
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let dir = String::from_utf16(&buf[..len]).context("WinFsp InstallDir")?;
        let dll = if cfg!(target_arch = "aarch64") {
            "winfsp-a64.dll"
        } else {
            "winfsp-x64.dll"
        };
        let path = std::path::Path::new(&dir).join("bin").join(dll);
        if !path.is_absolute() {
            return Err(anyhow!("WinFsp InstallDir is not absolute: {dir:?}"));
        }
        let module = unsafe {
            LoadLibraryExW(
                wide(&path.to_string_lossy()).as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            let err = std::io::Error::last_os_error();
            return Err(anyhow!("loading {}: {err}", path.display()));
        }
        Ok(())
    }

    /// Mount the given ext4 source on a Windows mount point.
    ///
    /// `mount_point` accepts a drive letter (`X:`) or a path to an empty
    /// directory. Blocks until the user presses Ctrl-C, then unmounts.
    pub fn run(mount: Mount, mount_point: &str) -> Result<()> {
        load_winfsp()?;
        let _init = winfsp::winfsp_init().context("WinFsp not installed?")?;

        let ctx = Ext4Context::new(mount)?;

        let mut params = VolumeParams::new();
        params
            .sector_size(4096)
            .sectors_per_allocation_unit(1)
            .max_component_length(255)
            .file_info_timeout(1000)
            .case_sensitive_search(true)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .pass_query_directory_filename(true)
            .read_only_volume(true)
            .filesystem_name("ext4");
        // The guard strategy is named rather than inferred. 0.13.0 has
        // two impls whose methods collide when S is open -- a general
        // one over any OperationGuardStrategy and a FineGuard-specific
        // one requiring the context to be Sync -- so leaving it to
        // inference is E0034, "multiple applicable items in scope", at
        // the mount call rather than here.
        //
        // FineGuard is what this driver wants: WinFsp guards namespace
        // operations with a read-write lock and leaves file I/O
        // concurrent, so reads on different files do not serialise.
        let mut host = FileSystemHost::<_, FineGuard>::new_with_options(
            FileSystemParams {
                use_dir_info_by_name: true,
                volume_params: params,
                debug_mode: DebugMode::none(),
            },
            ctx,
        )
        .map_err(|e| anyhow!("FileSystemHost::new failed: {e}"))?;

        // FileSystemHost::mount accepts any S where &S: Into<MountPoint>,
        // and `&str: AsRef<OsStr>` satisfies the existing blanket impl.
        host.mount(mount_point)
            .map_err(|e| anyhow!("mount({mount_point}) failed: {e}"))?;
        host.start()
            .map_err(|e| anyhow!("FileSystemHost::start failed: {e}"))?;

        println!("ext4 mounted at {mount_point} (RO). Ctrl-C to unmount.");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        // Block until Ctrl-C; WinFsp's host runs on its own threads.
        let (tx, rx) = std::sync::mpsc::channel();
        ctrlc::set_handler(move || {
            let _ = tx.send(());
        })
        .ok();
        let _ = rx.recv();

        host.stop();
        host.unmount();
        Ok(())
    }
}

#[cfg(all(windows, feature = "mount"))]
pub use winfsp_adapter::run;

#[cfg(test)]
mod name_tests {
    use super::{name_from_windows, name_to_windows};

    #[test]
    fn names_windows_cannot_hold_are_mapped_and_come_back() {
        for name in ["a:b", "q?*", "..\\..\\x", "l<g>|\"", "dot.", "sp ", "...", "\u{1}"] {
            let shown = name_to_windows(name);
            assert!(!shown.contains(super::is_reserved), "{name:?}: {shown:?}");
            assert!(!shown.ends_with(['.', ' ']), "{name:?}: {shown:?}");
            assert_eq!(name_from_windows(&shown), name);
        }
        assert_eq!(name_to_windows("a:b"), "a\u{f03a}b");
    }

    #[test]
    fn ordinary_names_are_unchanged() {
        for name in [".", "..", ".bashrc", "a b.txt", "caf\u{e9}", "\u{65e5}\u{672c}"] {
            assert_eq!(name_to_windows(name), name);
            assert_eq!(name_from_windows(name), name);
        }
    }
}

#[cfg(test)]
mod listing_tests {
    //! A directory entry that cannot be stat'ed fails the listing rather
    //! than vanishing from it.
    //!
    //! The WinFsp `read_directory` callback skipped any entry whose stat
    //! failed, so a directory whose children could not be read listed to
    //! Windows as short, or empty, with no error. These list a volume,
    //! made through the C ABI, through a device that starts failing on
    //! demand, so the failure is a real read error from the real read
    //! path.

    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::sync::Mutex;

    /// How many files `/manyentries` holds: enough that their inodes
    /// span several inode-table blocks.
    const ENTRIES: usize = 200;

    /// The volume's size.
    const SIZE: usize = 16 << 20;

    /// A disk in memory. Once `fail_all` is set every read fails, as the
    /// device's would.
    struct MemDisk {
        bytes: Mutex<Vec<u8>>,
        fail_all: AtomicBool,
        /// Writes that still reach the disk; every one after fails.
        writes_left: AtomicI64,
    }

    unsafe extern "C" fn mem_read(
        ctx: *mut c_void,
        buf: *mut c_void,
        offset: u64,
        length: u64,
    ) -> c_int {
        let disk = unsafe { &*(ctx as *const MemDisk) };
        if disk.fail_all.load(Ordering::SeqCst) {
            return -1;
        }
        let bytes = disk.bytes.lock().unwrap();
        let (start, end) = (offset as usize, (offset + length) as usize);
        if end > bytes.len() {
            return -1;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes[start..end].as_ptr(), buf.cast(), end - start)
        };
        0
    }

    unsafe extern "C" fn mem_write(
        ctx: *mut c_void,
        buf: *const c_void,
        offset: u64,
        length: u64,
    ) -> c_int {
        let disk = unsafe { &*(ctx as *const MemDisk) };
        if disk.writes_left.fetch_sub(1, Ordering::SeqCst) <= 0 {
            return -1;
        }
        let mut bytes = disk.bytes.lock().unwrap();
        let (start, end) = (offset as usize, (offset + length) as usize);
        if end > bytes.len() {
            return -1;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(buf.cast(), bytes[start..end].as_mut_ptr(), end - start)
        };
        0
    }

    unsafe extern "C" fn mem_flush(_ctx: *mut c_void) -> c_int {
        0
    }

    impl MemDisk {
        fn cfg(&self) -> fs_ext4_blockdev_cfg_t {
            fs_ext4_blockdev_cfg_t {
                read: Some(mem_read),
                context: self as *const MemDisk as *mut c_void,
                size_bytes: SIZE as u64,
                block_size: 0,
                write: Some(mem_write),
                flush: Some(mem_flush),
            }
        }
    }

    fn c(path: &str) -> CString {
        CString::new(path).unwrap()
    }

    /// A volume holding `/manyentries` with `ENTRIES` empty files and a
    /// symlink whose target does not exist, mounted read-only. The disk
    /// is boxed so the pointer the C ABI holds stays put; it must outlive
    /// the mount, so it is returned first and dropped last.
    fn volume() -> (Box<MemDisk>, Mount) {
        let disk = Box::new(MemDisk {
            bytes: Mutex::new(vec![0; SIZE]),
            fail_all: AtomicBool::new(false),
            writes_left: AtomicI64::new(i64::MAX),
        });
        let cfg = disk.cfg();
        let rc = unsafe { fs_ext4_mkfs(&cfg, std::ptr::null(), std::ptr::null()) };
        assert_eq!(rc, 0, "mkfs: {}", crate::cmd::last_err());

        let fs = unsafe { fs_ext4_mount_rw_with_callbacks(&cfg) };
        assert!(!fs.is_null(), "mount rw: {}", crate::cmd::last_err());
        let rw = Mount {
            fs,
            cb_ctx: None,
        };
        let dir = c("/manyentries");
        assert_ne!(
            unsafe { fs_ext4_mkdir(rw.fs, dir.as_ptr(), 0o755) },
            0,
            "mkdir: {}",
            crate::cmd::last_err()
        );
        for i in 1..=ENTRIES {
            let p = c(&format!("/manyentries/entry-{i}.txt"));
            assert_ne!(
                unsafe { fs_ext4_create(rw.fs, p.as_ptr(), 0o644) },
                0,
                "create entry-{i}.txt: {}",
                crate::cmd::last_err()
            );
        }
        let (target, link) = (c("/nowhere-at-all"), c("/manyentries/dangling-link"));
        assert_ne!(
            unsafe { fs_ext4_symlink(rw.fs, target.as_ptr(), link.as_ptr()) },
            0,
            "symlink: {}",
            crate::cmd::last_err()
        );
        drop(rw);

        let fs = unsafe { fs_ext4_mount_with_callbacks(&cfg) };
        assert!(!fs.is_null(), "mount ro: {}", crate::cmd::last_err());
        let ro = Mount {
            fs,
            cb_ctx: None,
        };
        (disk, ro)
    }

    /// Linux keeps `..` outside the index of an indexed directory, and can
    /// leave the old directory-block checksum marker in the index block. The
    /// library then refused the block and lost `..`, which hid every `../`
    /// symlink in a large directory. Gives `/manyentries` such a block.
    #[test]
    fn parent_of_a_linux_indexed_directory_resolves() {
        use fs_ext4::checksum::Checksummer;

        let (disk, mount) = volume();
        let (_, attr) = stat_resolved(mount.fs, "/manyentries").expect("stat");
        let ino = attr.inode as u32;
        drop(mount);
        {
            let mut b = disk.bytes.lock().unwrap();
            let u16_at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
            let u32_at = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
            let sb = 1024;
            assert_ne!(u32_at(&b, sb + 100) & 0x400, 0, "metadata_csum");
            assert_eq!(u32_at(&b, sb + 96) & 0x2000, 0, "seed is the UUID's");
            let bs = 1024usize << u32_at(&b, sb + 24);
            let csum = Checksummer {
                seed: fs_ext4::checksum::linux_crc32c(!0, &b[sb + 0x68..sb + 0x78]),
                enabled: true,
            };
            let desc = if bs == 1024 { 2048 } else { bs };
            let isize = u16_at(&b, sb + 88) as usize;
            let node = u32_at(&b, desc + 8) as usize * bs + (ino as usize - 1) * isize;
            let gen = u32_at(&b, node + 100);
            assert!(csum.verify_inode(ino, gen, &b[node..node + isize]), "found the inode");
            // The first extent, in the inode's own extent leaf.
            assert_eq!((u16_at(&b, node + 40), u16_at(&b, node + 46)), (0xF30A, 0));
            assert_eq!(u32_at(&b, node + 52), 0);
            assert!(u16_at(&b, node + 56) >= 2, "two blocks in the first extent");
            let first = u32_at(&b, node + 60) as usize * bs;

            let parent = u32_at(&b, first + 12);
            let limit = (bs - 40) / 8;
            let mut root = vec![0u8; bs];
            root[0..4].copy_from_slice(&ino.to_le_bytes());
            root[4..9].copy_from_slice(&[12, 0, 1, 2, b'.']);
            root[12..16].copy_from_slice(&parent.to_le_bytes());
            root[16..18].copy_from_slice(&((bs - 12) as u16).to_le_bytes());
            root[18..22].copy_from_slice(&[2, 2, b'.', b'.']);
            root[28..30].copy_from_slice(&[1, 8]);
            root[32..34].copy_from_slice(&(limit as u16).to_le_bytes());
            root[34..40].copy_from_slice(&[1, 0, 1, 0, 0, 0]);
            // The marker Linux leaves in the index checksum's reserved word.
            root[32 + limit * 8..36 + limit * 8].copy_from_slice(&[12, 0, 0, 0xDE]);
            assert!(csum.patch_dx_tail(ino, gen, &mut root, 32));
            b[first..first + bs].copy_from_slice(&root);

            let flags = u32_at(&b, node + 32) | 0x1000;
            b[node + 32..node + 36].copy_from_slice(&flags.to_le_bytes());
            let (lo, hi) = csum
                .compute_inode_checksum(ino, gen, &b[node..node + isize])
                .expect("inode checksum");
            b[node + 0x7C..node + 0x7E].copy_from_slice(&lo.to_le_bytes());
            b[node + 0x82..node + 0x84].copy_from_slice(&hi.to_le_bytes());
            assert!(csum.verify_inode(ino, gen, &b[node..node + isize]));
        }

        let fs = unsafe { fs_ext4_mount_with_callbacks(&disk.cfg()) };
        assert!(!fs.is_null(), "mount: {}", crate::cmd::last_err());
        let mount = Mount { fs, cb_ctx: None };
        let (_, attr) = stat_resolved(mount.fs, "/manyentries/../lost+found")
            .unwrap_or_else(|e| panic!("errno {e}: {}", crate::cmd::last_err()));
        assert!(matches!(attr.file_type, fs_ext4_file_type_t::Dir));
    }

    /// Every name `walk_dir` hands `emit` for `/manyentries`, resuming
    /// after `resume_after`, with `emit` saying stop once it holds `cap`.
    fn list(
        mount: &Mount,
        resume_after: Option<&str>,
        cap: usize,
    ) -> (Vec<String>, std::result::Result<(), c_int>) {
        let mut names = Vec::new();
        let got = walk_dir(mount.fs, "/manyentries", resume_after, |name, _| {
            names.push(name.to_owned());
            names.len() < cap
        });
        (names, got)
    }

    /// With nothing failing, every entry is listed, `.` and `..`
    /// included, and the dangling symlink is left out as it always was.
    #[test]
    fn a_readable_directory_lists_every_entry() {
        let (_disk, mount) = volume();
        let (names, got) = list(&mount, None, usize::MAX);
        assert_eq!(got, Ok(()));
        assert_eq!(names.len(), ENTRIES + 2, "every file, and . and ..");
        assert!(names.iter().any(|n| n == "."));
        assert!(names.iter().any(|n| n == ".."));
        assert!(
            !names.iter().any(|n| n == "dangling-link"),
            "a symlink whose target does not resolve is left out"
        );
    }

    /// A listing resumes after the marker WinFsp hands back, and stops
    /// when `emit` says the buffer is full.
    #[test]
    fn a_listing_resumes_after_the_marker_and_stops_when_full() {
        let (_disk, mount) = volume();
        let (all, _) = list(&mount, None, usize::MAX);
        let (rest, got) = list(&mount, Some(&all[9]), usize::MAX);
        assert_eq!(got, Ok(()));
        assert_eq!(rest, all[10..], "everything after the marker");
        let (first, got) = list(&mount, None, 3);
        assert_eq!(got, Ok(()));
        assert_eq!(first, all[..3], "stopped once the buffer was full");
    }

    /// An entry that cannot be stat'ed fails the listing rather than
    /// vanishing from it.
    #[test]
    fn an_entry_that_cannot_be_stated_fails_the_listing_rather_than_vanishing() {
        let (disk, mount) = volume();
        let mut names = Vec::new();
        // The directory is open and read by the time the first entry is
        // handed over; from then on the device fails every read.
        let got = walk_dir(mount.fs, "/manyentries", None, |name, _| {
            names.push(name.to_owned());
            disk.fail_all.store(true, Ordering::SeqCst);
            true
        });
        disk.fail_all.store(false, Ordering::SeqCst);
        match got {
            Ok(()) => panic!(
                "entries that could not be stat'ed were dropped: {} of {} listed, no error",
                names.len(),
                ENTRIES + 2
            ),
            Err(errno) => assert_ne!(
                errno, ENOENT,
                "a read failure must not look like a missing entry, which is left out"
            ),
        }
    }

    /// Power is cut after each possible write of a file creation. The
    /// read-only mount that follows must open, list every older file, and
    /// leave the disk byte-identical, including when the journal still
    /// holds a transaction to replay.
    ///
    /// Needs a volume with a journal, which `fs_ext4_mkfs` does not make:
    /// `EXT4_TEST_IMAGE` names a small ext4 image written by Linux.
    #[test]
    #[ignore = "set EXT4_TEST_IMAGE to a journalled ext4 image"]
    fn a_read_only_mount_after_a_power_cut_reads_and_changes_nothing() {
        let clean = std::fs::read(std::env::var("EXT4_TEST_IMAGE").unwrap()).unwrap();
        let disk = MemDisk {
            bytes: Mutex::new(clean.clone()),
            fail_all: AtomicBool::new(false),
            writes_left: AtomicI64::new(i64::MAX),
        };
        let size_bytes = clean.len() as u64;
        let root = |mount: &Mount| {
            let mut names = Vec::new();
            let got = walk_dir(mount.fs, "/", None, |n, _| {
                names.push(n.to_owned());
                true
            });
            assert_eq!(got, Ok(()));
            names
        };
        let mut old: Vec<String> = Vec::new();
        let (mut needed_recovery, mut replayed, mut finished) = (0, 0, false);
        for cut in 0..200 {
            *disk.bytes.lock().unwrap() = clean.clone();
            let cfg = fs_ext4_blockdev_cfg_t {
                size_bytes,
                ..disk.cfg()
            };
            disk.writes_left.store(cut, Ordering::SeqCst);
            let fs = unsafe { fs_ext4_mount_rw_with_callbacks(&cfg) };
            if !fs.is_null() {
                let p = c("/late.txt");
                finished = unsafe { fs_ext4_create(fs, p.as_ptr(), 0o644) } != 0;
                unsafe { fs_ext4_umount(fs) };
            }
            finished &= disk.writes_left.load(Ordering::SeqCst) >= 0;

            let before = disk.bytes.lock().unwrap().clone();
            // s_feature_incompat's RECOVER bit.
            needed_recovery += usize::from(before[1024 + 0x60] & 0x4 != 0);
            let ro_cfg = fs_ext4_blockdev_cfg_t {
                size_bytes,
                write: None,
                flush: None,
                ..disk.cfg()
            };
            let fs = unsafe { fs_ext4_mount_with_callbacks(&ro_cfg) };
            assert!(!fs.is_null(), "cut {cut}: {}", crate::cmd::last_err());
            let mount = Mount { fs, cb_ctx: None };
            let names = root(&mount);
            if old.is_empty() {
                // Cut 0 wrote nothing: these are the image's own files.
                old = names.clone();
            }
            assert!(old.iter().all(|n| names.contains(n)), "cut {cut}: {names:?}");
            replayed += usize::from(
                before[1024 + 0x60] & 0x4 != 0 && names.iter().any(|n| n == "late.txt"),
            );
            drop(mount);
            assert!(
                *disk.bytes.lock().unwrap() == before,
                "cut {cut}: the read-only mount changed the disk"
            );
            if finished {
                break;
            }
        }
        assert!(finished, "the sweep never reached an uninterrupted create");
        println!("dirty journals: {needed_recovery}, of which showed the new file: {replayed}");
        assert!(needed_recovery > 0, "no cut left a journal to replay");
        assert!(replayed > 0, "no committed transaction was replayed in memory");
    }
}
