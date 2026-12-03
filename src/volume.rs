//! Low-level volume access for the search index: fast folder listings that carry file IDs,
//! and the NTFS change journal (USN journal), read without administrator rights.
//!
//! The journal lets a start catch up with what changed while Folio wasn't running by
//! listing only the folders it names, instead of walking whole drives again.
//! `FSCTL_QUERY_USN_JOURNAL` works on any handle on the volume; records are read with
//! `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL` (Windows 10 1709+), which leaves out the names but
//! keeps each record's parent folder ID: enough to know which folders to list again.

use std::collections::HashSet;
use std::path::Path;

/// One directory entry from [`list`].
pub struct Entry {
    pub name: String,
    pub attrs: u32,
    /// Last modified, seconds since 1970 (0 = unknown).
    pub mtime: u32,
    /// The file ID (0 when the file system doesn't give one).
    pub id: u64,
}

/// Where a volume's change journal stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Journal {
    /// Changes when the journal is deleted and created again: older positions mean nothing.
    pub id: u64,
    /// The oldest record still kept.
    pub first: i64,
    /// Where the next record will go.
    pub next: i64,
}

/// Why changes since a saved position can't be read: the caller walks the folder instead.
#[derive(Debug, PartialEq, Eq)]
pub enum Gap {
    /// Another journal, records dropped before we read them, or too much changed.
    Lost,
    /// No journal, or the read failed.
    Unreadable,
}

/// Seconds since 1970 from a FILETIME value (100 ns ticks since 1601).
fn filetime_secs(ft: i64) -> u32 {
    const EPOCH_DIFF: i64 = 11_644_473_600;
    let secs = ft / 10_000_000 - EPOCH_DIFF;
    secs.clamp(0, u32::MAX as i64) as u32
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Ioctl::{
        FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1, USN_JOURNAL_DATA_V0, USN_RECORD_V2,
    };
    use windows::core::PCWSTR;

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// The path as a NUL-terminated wide string, with the `\\?\` prefix so long paths work.
    fn wide(path: &Path) -> Vec<u16> {
        let s = path.as_os_str().to_string_lossy();
        let long = if s.starts_with(r"\\?\") {
            s.into_owned()
        } else if let Some(unc) = s.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{unc}")
        } else if s.as_bytes().get(1) == Some(&b':') {
            format!(r"\\?\{s}")
        } else {
            s.into_owned()
        };
        std::ffi::OsStr::new(&long).encode_wide().chain(Some(0)).collect()
    }

    fn open(path: &Path, access: u32) -> Option<Handle> {
        let w = wide(path);
        unsafe {
            CreateFileW(
                PCWSTR(w.as_ptr()),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .ok()
        .map(Handle)
    }

    /// Lists a folder in large batches (one call returns hundreds of entries), with file IDs.
    pub fn list(dir: &Path) -> std::io::Result<Vec<Entry>> {
        let h = open(dir, GENERIC_READ.0).ok_or_else(std::io::Error::last_os_error)?;
        // u64 elements: the records hold 8-byte fields.
        let mut buf = vec![0u64; 8 * 1024];
        let bytes = (buf.len() * 8) as u32;
        let mut out = Vec::new();
        let mut first = true;
        loop {
            let class = if first { FileIdBothDirectoryRestartInfo } else { FileIdBothDirectoryInfo };
            if let Err(e) = unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr() as *mut _, bytes) } {
                // ERROR_NO_MORE_FILES ends a listing.
                const NO_MORE_FILES: i32 = 0x8007_0012u32 as i32;
                if e.code().0 == NO_MORE_FILES {
                    break;
                }
                return Err(std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF));
            }
            first = false;
            let base = buf.as_ptr() as *const u8;
            let mut off = 0usize;
            loop {
                // SAFETY: the API fills the buffer with chained records; offsets stay inside it.
                let info = unsafe { &*(base.add(off) as *const FILE_ID_BOTH_DIR_INFO) };
                let name = unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), info.FileNameLength as usize / 2) };
                let dots = name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16];
                if !dots {
                    out.push(Entry {
                        name: String::from_utf16_lossy(name),
                        attrs: info.FileAttributes,
                        mtime: filetime_secs(info.LastWriteTime),
                        id: info.FileId as u64,
                    });
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                off += info.NextEntryOffset as usize;
            }
        }
        Ok(out)
    }

    /// The file ID of a file or folder (as the journal names parents).
    pub fn file_id(path: &Path) -> Option<u64> {
        let h = open(path, FILE_READ_ATTRIBUTES.0)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(h.0, &mut info) }.ok()?;
        Some(((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64)
    }

    fn query_handle(h: &Handle) -> Option<Journal> {
        let mut jd = USN_JOURNAL_DATA_V0::default();
        let mut got = 0u32;
        unsafe {
            DeviceIoControl(
                h.0,
                FSCTL_QUERY_USN_JOURNAL,
                None,
                0,
                Some(&mut jd as *mut _ as *mut _),
                std::mem::size_of_val(&jd) as u32,
                Some(&mut got),
                None,
            )
        }
        .ok()?;
        Some(Journal { id: jd.UsnJournalID, first: jd.FirstUsn, next: jd.NextUsn })
    }

    /// The change journal of the volume holding `path` (`None`: no journal, e.g. FAT or a
    /// network drive).
    pub fn journal(path: &Path) -> Option<Journal> {
        query_handle(&open(path, FILE_READ_ATTRIBUTES.0)?)
    }

    /// IDs of the folders whose entries changed since `from` (a `next` saved earlier from
    /// journal `id`), and the position read up to. More than `max` folders counts as
    /// [`Gap::Lost`]: walking again is then cheaper.
    pub fn changed_folders(path: &Path, id: u64, from: i64, max: usize) -> Result<(HashSet<u64>, i64), Gap> {
        let h = open(path, FILE_READ_ATTRIBUTES.0).ok_or(Gap::Unreadable)?;
        let j = query_handle(&h).ok_or(Gap::Unreadable)?;
        if j.id != id || from < j.first || from > j.next {
            return Err(Gap::Lost);
        }
        let mut req = READ_USN_JOURNAL_DATA_V1 {
            StartUsn: from,
            ReasonMask: u32::MAX,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: id,
            MinMajorVersion: 2,
            MaxMajorVersion: 2,
        };
        let mut buf = vec![0u64; 8 * 1024];
        let bytes = buf.len() * 8;
        let mut folders = HashSet::new();
        let mut at = from;
        while at < j.next {
            let mut got = 0u32;
            let r = unsafe {
                DeviceIoControl(
                    h.0,
                    FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                    Some(&req as *const _ as *const _),
                    std::mem::size_of_val(&req) as u32,
                    Some(buf.as_mut_ptr() as *mut _),
                    bytes as u32,
                    Some(&mut got),
                    None,
                )
            };
            if r.is_err() {
                // Records were dropped while reading, or the journal was reset.
                return Err(match query_handle(&h) {
                    Some(now) if now.id == id && at >= now.first => Gap::Unreadable,
                    _ => Gap::Lost,
                });
            }
            let got = got as usize;
            if got < 8 {
                break;
            }
            let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, got) };
            let next = i64::from_le_bytes(raw[..8].try_into().unwrap());
            let mut off = 8usize;
            while off + std::mem::size_of::<USN_RECORD_V2>() <= got {
                // SAFETY: bounds checked above; the read doesn't assume alignment.
                let rec: USN_RECORD_V2 = unsafe { std::ptr::read_unaligned(raw.as_ptr().add(off) as *const USN_RECORD_V2) };
                if rec.RecordLength == 0 {
                    break;
                }
                if rec.MajorVersion == 2 {
                    folders.insert(rec.ParentFileReferenceNumber);
                    if folders.len() > max {
                        return Err(Gap::Lost);
                    }
                }
                off += rec.RecordLength as usize;
            }
            if next <= at {
                break;
            }
            at = next;
            req.StartUsn = next;
        }
        Ok((folders, at))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn list(dir: &Path) -> std::io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir)?.flatten() {
            let Ok(md) = e.metadata() else { continue };
            let mtime = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as u32);
            let attrs = if md.is_dir() { 0x10 } else { 0 };
            out.push(Entry { name: e.file_name().to_string_lossy().into_owned(), attrs, mtime, id: 0 });
        }
        Ok(out)
    }

    pub fn file_id(_: &Path) -> Option<u64> {
        None
    }

    pub fn journal(_: &Path) -> Option<Journal> {
        None
    }

    pub fn changed_folders(_: &Path, _: u64, _: i64, _: usize) -> Result<(HashSet<u64>, i64), Gap> {
        Err(Gap::Unreadable)
    }
}

pub use imp::*;

/// `FILE_ATTRIBUTE_DIRECTORY`.
pub const ATTR_DIRECTORY: u32 = 0x10;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tests::TempDir;

    #[test]
    fn lists_with_ids_and_times() {
        let t = TempDir::new("volume-list");
        std::fs::create_dir(t.0.as_path().join("sub")).unwrap();
        std::fs::write(t.0.as_path().join("café.txt"), "x").unwrap();
        let mut l = list(t.0.as_path()).unwrap();
        l.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(l.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["café.txt", "sub"]);
        assert!(l[1].attrs & ATTR_DIRECTORY != 0 && l[0].attrs & ATTR_DIRECTORY == 0);
        assert!(l[0].mtime > 1_600_000_000);
        if cfg!(windows) {
            assert_eq!(Some(l[1].id), file_id(&t.0.as_path().join("sub")), "listing IDs match the folder's own");
        }
        assert!(list(&t.0.as_path().join("missing")).is_err());
    }

    #[test]
    fn journal_names_changed_folders() {
        let t = TempDir::new("volume-usn");
        let Some(j) = journal(t.0.as_path()) else {
            eprintln!("no change journal on this volume; skipped");
            return;
        };
        std::fs::write(t.0.as_path().join("a.txt"), b"x").unwrap();
        let (folders, next) = changed_folders(t.0.as_path(), j.id, j.next, 1_000_000).unwrap();
        assert!(next >= j.next);
        assert!(folders.contains(&file_id(t.0.as_path()).unwrap()));
        assert_eq!(changed_folders(t.0.as_path(), j.id ^ 1, j.next, 10).unwrap_err(), Gap::Lost);
    }
}
