use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::platform::win32::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, ERROR_ACCESS_DENIED, ERROR_DISK_FULL,
    ERROR_FILE_NOT_FOUND, ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION,
    ERROR_UNABLE_TO_MOVE_REPLACEMENT_2, FILE_ALLOCATION_INFO, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_SEQUENTIAL_SCAN, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
    FileAllocationInfo, GETFINALPATHNAMEBYHANDLE_FLAGS, GetFileInformationByHandle, GetFileType,
    GetFinalPathNameByHandleW, HANDLE, MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING,
    OwnedHandle, PCWSTR, REPLACEFILE_IGNORE_ACL_ERRORS, REPLACEFILE_IGNORE_MERGE_ERRORS,
    ReplaceFileW, SetFileAttributesW, SetFileInformationByHandle, VOLUME_NAME_DOS,
    strip_os_error_code,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileAttrs(u32);

impl FileAttrs {
    pub(crate) fn preserved_hidden_system(self) -> Option<Self> {
        let masked = self.0 & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0);
        (masked != 0).then_some(Self(masked))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileTargetProbe {
    Missing,
    Directory,
    ReadOnly,
    Existing { attrs: FileAttrs },
    Hardlink,
}

#[derive(Debug)]
pub(crate) enum ReplaceError {
    UnableToMoveReplacement {
        err: io::Error,
        temp_path: PathBuf,
        backup_path: Option<PathBuf>,
    },
    Other(io::Error),
}

impl fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnableToMoveReplacement { err, .. } => {
                write!(f, "unable to move replacement file: {err}")
            }
            Self::Other(err) => fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for ReplaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::UnableToMoveReplacement { err, .. } | Self::Other(err) => Some(err),
        }
    }
}

fn to_wide_nul(path: &Path) -> Vec<u16> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    wide
}

pub(crate) fn format_os_error(err: &io::Error) -> String {
    strip_os_error_code(&err.to_string())
}

pub(crate) fn open_sequential_read(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN.0)
        .open(path)
}

pub(crate) fn is_disk_file(file: &File) -> bool {
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: Valid file handle owned by `file`.
    let ty = unsafe { GetFileType(handle) };
    ty == FILE_TYPE_DISK
}

fn final_path_by_handle(handle: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 512];
    let flags = GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0);
    // SAFETY: Valid file handle and writable UTF-16 output buffer.
    let len = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) } as usize;
    if len == 0 {
        return None;
    }
    if len >= buf.len() {
        buf.resize(len + 1, 0);
        // SAFETY: Re-query with exact required capacity.
        let len2 = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) } as usize;
        if len2 == 0 || len2 >= buf.len() {
            return None;
        }
        return Some(PathBuf::from(OsString::from_wide(&buf[..len2])));
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len])))
}

pub(crate) fn final_path_for_file(file: &File) -> Option<PathBuf> {
    final_path_by_handle(HANDLE(file.as_raw_handle()))
}

fn open_metadata_handle(path: &Path) -> io::Result<OwnedHandle> {
    let wide = to_wide_nul(path);
    // SAFETY: Metadata-only handle (dwDesiredAccess = 0) with FILE_FLAG_BACKUP_SEMANTICS opens both files and dirs.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
        )
    }
    .map_err(crate::platform::win32::Error::to_io_error)?;
    // SAFETY: `CreateFileW` returned `Ok(raw)` with a uniquely owned non-invalid handle.
    Ok(unsafe { OwnedHandle::from_raw(raw) }.expect("valid handle from CreateFileW"))
}

pub(crate) fn final_path_for_existing(path: &Path) -> Option<PathBuf> {
    let handle = open_metadata_handle(path).ok()?;
    final_path_by_handle(handle.raw())
}

pub(crate) fn probe_file_target(path: &Path) -> io::Result<FileTargetProbe> {
    let handle = match open_metadata_handle(path) {
        Ok(h) => h,
        Err(err) => {
            if matches!(
                err.raw_os_error(),
                Some(code)
                    if code == ERROR_FILE_NOT_FOUND.0 as i32
                        || code == ERROR_PATH_NOT_FOUND.0 as i32
            ) {
                return Ok(FileTargetProbe::Missing);
            }
            return Err(err);
        }
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: Valid file handle and output struct.
    unsafe { GetFileInformationByHandle(handle.raw(), &mut info) }
        .map_err(crate::platform::win32::Error::to_io_error)?;
    drop(handle);

    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Ok(FileTargetProbe::Directory);
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY.0) != 0 {
        return Ok(FileTargetProbe::ReadOnly);
    }
    let attrs = FileAttrs(info.dwFileAttributes);
    if info.nNumberOfLinks > 1 {
        return Ok(FileTargetProbe::Hardlink);
    }
    Ok(FileTargetProbe::Existing { attrs })
}

pub(crate) fn set_file_attributes(path: &Path, attrs: FileAttrs) -> io::Result<()> {
    let wide = to_wide_nul(path);
    // SAFETY: Valid NUL-terminated UTF-16 path passed to SetFileAttributesW.
    unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attrs.0)) }
        .map_err(crate::platform::win32::Error::to_io_error)
}

pub(crate) fn preallocate_file(file: &File, bytes: u64) -> io::Result<()> {
    let Ok(alloc_size) = i64::try_from(bytes) else {
        return Ok(());
    };
    let info = FILE_ALLOCATION_INFO {
        AllocationSize: alloc_size,
    };
    // SAFETY: Valid file handle and FILE_ALLOCATION_INFO struct.
    let res = unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileAllocationInfo,
            (&info as *const FILE_ALLOCATION_INFO).cast(),
            std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
        )
    };
    if let Err(err) = res {
        let io_err = err.to_io_error();
        if io_err.raw_os_error() == Some(ERROR_DISK_FULL.0 as i32) {
            return Err(io_err);
        }
    }
    Ok(())
}

pub(crate) fn move_file_replace(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = to_wide_nul(src);
    let dst_w = to_wide_nul(dst);
    // SAFETY: Valid NUL-terminated UTF-16 paths passed to MoveFileExW.
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
    }
    .map_err(crate::platform::win32::Error::to_io_error)
}

pub(crate) fn replace_file_atomic(target: &Path, temp: &Path, backup: &Path) -> Result<(), ReplaceError> {
    let target_w = to_wide_nul(target);
    let temp_w = to_wide_nul(temp);
    let backup_w = to_wide_nul(backup);
    let flags = REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS;

    let mut last_err = io::Error::from_raw_os_error(0);
    for attempt in 0..5 {
        // SAFETY: Valid NUL-terminated UTF-16 paths passed to ReplaceFileW.
        match unsafe {
            ReplaceFileW(
                PCWSTR(target_w.as_ptr()),
                PCWSTR(temp_w.as_ptr()),
                PCWSTR(backup_w.as_ptr()),
                flags,
            )
        } {
            Ok(()) => return Ok(()),
            Err(err) => last_err = err.to_io_error(),
        }
        let retryable = matches!(
            last_err.raw_os_error(),
            Some(code)
                if code == ERROR_ACCESS_DENIED.0 as i32
                    || code == ERROR_SHARING_VIOLATION.0 as i32
                    || code == ERROR_LOCK_VIOLATION.0 as i32
        );
        if retryable && attempt < 4 {
            thread::sleep(Duration::from_millis(25));
        } else {
            break;
        }
    }

    if last_err.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0 as i32) {
        // Error 1177: preserve synced temp file; try restoring backup if target vanished.
        let backup_kept = if !target.exists() && fs::rename(backup, target).is_ok() {
            None
        } else {
            Some(backup.to_path_buf())
        };
        return Err(ReplaceError::UnableToMoveReplacement {
            err: last_err,
            temp_path: temp.to_path_buf(),
            backup_path: backup_kept,
        });
    }

    Err(ReplaceError::Other(last_err))
}
