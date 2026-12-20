use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_SHARING_VIOLATION, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, MoveFileExW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

/// File durability operations used by part-file writers.
///
/// Production uses [`OsPartSyncer`]; tests inject a failing or lagging implementation to
/// prove the persisted resume watermark never runs ahead of confirmed disk data.
pub trait PartSyncer: Send + Sync {
    fn sync_data(&self, file: &File) -> io::Result<()>;
    fn sync_all(&self, file: &File) -> io::Result<()>;
}

/// [`PartSyncer`] backed by the OS (`File::sync_data` / `FlushFileBuffers`).
pub struct OsPartSyncer;

impl PartSyncer for OsPartSyncer {
    fn sync_data(&self, file: &File) -> io::Result<()> {
        file.sync_data()
    }

    fn sync_all(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }
}

/// Standardized temporary file path `<dir>/<filename>.magicpart`.
pub fn magicpart_path(dir: &Path, filename: &str) -> PathBuf {
    dir.join(format!("{filename}.magicpart"))
}

/// Checks whether a path is a Windows symlink or NTFS junction (reparse point).
pub fn is_reparse_point(path: &Path) -> bool {
    let wide = to_wide_null(path.as_os_str());
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return false;
    }
    (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

/// Bounded allocation step for filesystems without sparse-file support (FAT32/exFAT).
pub const NON_SPARSE_ALLOC_STEP_BYTES: u64 = 4 * 1024 * 1024;

/// Opens or creates a `.magicpart` file with `FILE_SHARE_READ | FILE_SHARE_WRITE`
/// and attempts to mark it sparse (`FSCTL_SET_SPARSE`).
///
/// Returns `(file, sparse)`. When `sparse` is `true` the caller may extend the file to its
/// full length up front (the NTFS fast path). When `false` (e.g. FAT32/exFAT rejected the
/// ioctl, or `force_non_sparse` simulated that in tests) an up-front `set_len` would make the
/// filesystem zero-fill the whole gap synchronously, so callers must grow the file in bounded,
/// cancellable steps.
pub fn open_or_create_part(path: &Path, force_non_sparse: bool) -> io::Result<(File, bool)> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)?;

    let sparse = !force_non_sparse && set_file_sparse(&file).is_ok();
    Ok((file, sparse))
}

/// Creates or opens a `.magicpart` file with `FILE_SHARE_READ | FILE_SHARE_WRITE`
/// and marks it sparse (`FSCTL_SET_SPARSE`) so high-offset writes avoid NTFS zero-fill stalls.
/// Convenience helper for callers that pre-size small files; the download manager uses
/// [`open_or_create_part`] plus bounded allocation on non-sparse volumes.
pub fn open_or_create_magicpart(path: &Path, total_bytes: Option<u64>) -> io::Result<File> {
    let (file, _sparse) = open_or_create_part(path, false)?;
    if let Some(len) = total_bytes {
        file.set_len(len)?;
    }
    Ok(file)
}

/// Opens an independent shared handle to an existing `.magicpart` file for a segment worker.
pub fn open_segment_handle(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
}

/// Writes `data` at exact `offset` using positioned Windows I/O (`seek_write`).
pub fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let written = file.seek_write(data, offset)?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "seek_write returned 0 bytes",
            ));
        }
        offset += written as u64;
        data = &data[written..];
    }
    Ok(())
}

/// Marks an open file handle as sparse on NTFS (`FSCTL_SET_SPARSE`).
pub fn set_file_sparse(file: &File) -> io::Result<()> {
    let handle = file.as_raw_handle() as HANDLE;
    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

const FINALIZE_MAX_ATTEMPTS: u32 = 8;
const FINALIZE_BACKOFF_INITIAL_MS: u64 = 25;
const FINALIZE_BACKOFF_MAX_MS: u64 = 400;

fn is_av_lock_error(e: &io::Error) -> bool {
    let raw = e.raw_os_error().map(|c| c as u32);
    raw == Some(ERROR_SHARING_VIOLATION) || raw == Some(ERROR_ACCESS_DENIED)
}

fn finalize_backoff_ms(attempt: u32) -> u64 {
    FINALIZE_BACKOFF_INITIAL_MS
        .saturating_mul(1u64 << attempt.min(4))
        .min(FINALIZE_BACKOFF_MAX_MS)
}

/// Opens the part file for a final whole-file flush and retries the same transient Windows
/// antivirus/indexer errors as the rename loop (`ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED`)
/// with exponential backoff.
async fn open_and_sync_final_part(path: PathBuf) -> io::Result<()> {
    for attempt in 0..FINALIZE_MAX_ATTEMPTS {
        let sync_path = path.clone();
        let res = tokio::task::spawn_blocking(move || -> io::Result<()> {
            let file = OpenOptions::new().write(true).open(&sync_path)?;
            file.sync_all()
        })
        .await
        .map_err(|e| io::Error::other(format!("finalize sync join error: {e}")))?;
        match res {
            Ok(()) => return Ok(()),
            Err(e) if is_av_lock_error(&e) && attempt + 1 < FINALIZE_MAX_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(finalize_backoff_ms(attempt))).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("finalize sync loop returns on the last attempt")
}

/// Atomically renames `temp_path` (`.magicpart`) into `dir` using `desired_filename`,
/// deduplicating (`name (1).ext`, `name (2).ext`, ...) without `MOVEFILE_REPLACE_EXISTING`
/// so concurrent completions never overwrite each other, and retrying Windows Defender
/// `ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED` with short exponential backoff.
pub async fn finalize_magicpart(
    temp_path: PathBuf,
    dir: PathBuf,
    desired_filename: String,
) -> io::Result<PathBuf> {
    // The durable watermark only proves bytes up to the last confirmed sync; flush any
    // remaining page-cache bytes before the rename makes the file visible under its final name.
    // Open and sync share the rename loop's AV-lock retry policy: a brief lock here must not
    // fail a fully downloaded file.
    open_and_sync_final_part(temp_path.clone()).await?;

    let (stem, ext) = split_stem_ext(&desired_filename);

    for suffix in 0u32..=9999 {
        let candidate_name = if suffix == 0 {
            desired_filename.clone()
        } else if ext.is_empty() {
            format!("{stem} ({suffix})")
        } else {
            format!("{stem} ({suffix}).{ext}")
        };
        let target_path = dir.join(&candidate_name);

        for attempt in 0..FINALIZE_MAX_ATTEMPTS {
            let src = temp_path.clone();
            let dst = target_path.clone();
            let res = tokio::task::spawn_blocking(move || move_file_no_replace(&src, &dst))
                .await
                .map_err(|e| io::Error::other(format!("finalize join error: {e}")))?;

            match res {
                Ok(()) => return Ok(target_path),
                Err(e) => {
                    let raw = e.raw_os_error().map(|c| c as u32);
                    if raw == Some(ERROR_ALREADY_EXISTS) || raw == Some(ERROR_FILE_EXISTS) {
                        // Another file already exists at this name; try next dedup suffix.
                        break;
                    }
                    if is_av_lock_error(&e) && attempt + 1 < FINALIZE_MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(finalize_backoff_ms(attempt)))
                            .await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "exhausted filename deduplication suffixes",
    ))
}

fn move_file_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = to_wide_null(src.as_os_str());
    let dst_w = to_wide_null(dst.as_os_str());
    // Intentionally omit MOVEFILE_REPLACE_EXISTING to prevent TOCTOU overwrite races.
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn split_stem_ext(filename: &str) -> (&str, &str) {
    match filename.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < filename.len() => (&filename[..idx], &filename[idx + 1..]),
        _ => (filename, ""),
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}
