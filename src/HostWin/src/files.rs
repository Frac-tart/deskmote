use crate::{feature_logic::filename, protocol::random};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    mem::{offset_of, size_of},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use windows::{
    Win32::{Foundation::*, Storage::FileSystem::*, System::Com::CoTaskMemFree, UI::Shell::*},
    core::PCWSTR,
};

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn open_directory(path: &Path) -> io::Result<File> {
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let meta = handle.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe directory",
        ));
    }
    Ok(handle)
}

pub struct PartialFile {
    file: File,
    dir: PathBuf,
    name: String,
    complete: bool,
    _directories: Vec<File>,
}
impl PartialFile {
    pub fn start(name: String, size: u64) -> Result<Self, &'static str> {
        let downloads = unsafe {
            let path = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None)
                .map_err(|_| "unsupported")?;
            let value = PathBuf::from(std::ffi::OsString::from_wide(path.as_wide()));
            CoTaskMemFree(Some(path.0.cast()));
            value
        };
        if !downloads.is_absolute() {
            return Err("unsupported");
        }
        // Pin each parent from the volume root before opening its child.
        let mut directories = Vec::new();
        for ancestor in downloads.ancestors().collect::<Vec<_>>().into_iter().rev() {
            directories.push(open_directory(ancestor).map_err(|_| "unsupported")?);
        }
        let dir = downloads.join("Deskmote");
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("unsupported"),
        }
        let directory = open_directory(&dir).map_err(|_| "unsupported")?;
        let mut path = vec![0u16; 32_768];
        let count = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(directory.as_raw_handle()),
                &mut path,
                FILE_NAME_OPENED,
            )
        } as usize;
        if count == 0 || count >= path.len() {
            return Err("unsupported");
        }
        let dir = PathBuf::from(std::ffi::OsString::from_wide(&path[..count]));
        directories.push(directory);
        let mut free = 0;
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide(&dir).as_ptr()), Some(&mut free), None, None) }
            .map_err(|_| "unsupported")?;
        if free < size + 1024 * 1024 * 1024 {
            return Err("noSpace");
        }
        let mut id = random();
        id[6] = id[6] & 0x0f | 0x40;
        id[8] = id[8] & 0x3f | 0x80;
        let token: String = id[..16]
            .iter()
            .enumerate()
            .map(|(index, b)| {
                let separator = if matches!(index, 4 | 6 | 8 | 10) {
                    "-"
                } else {
                    ""
                };
                format!("{separator}{b:02x}")
            })
            .collect();
        let part = dir.join(format!(".{token}.part"));
        let file = OpenOptions::new()
            .access_mode(GENERIC_WRITE.0 | DELETE.0)
            .share_mode(0)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&part)
            .map_err(|_| "broken")?;
        let transfer = Self {
            file,
            dir,
            name,
            complete: false,
            _directories: directories,
        };
        let mut zone = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(part.with_file_name(format!(".{token}.part:Zone.Identifier")))
            .map_err(|_| "broken")?;
        zone.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n")
            .and_then(|()| zone.sync_all())
            .map_err(|_| "broken")?;
        Ok(transfer)
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), &'static str> {
        self.file.write_all(bytes).map_err(|e| {
            if matches!(e.raw_os_error(), Some(39 | 112)) {
                "noSpace"
            } else {
                "broken"
            }
        })
    }

    pub fn finish(mut self, stopped: &AtomicBool) -> Result<(), &'static str> {
        self.file.sync_all().map_err(|_| "broken")?;
        for ordinal in 1..=10_000 {
            if stopped.load(Ordering::Acquire) {
                return Err("broken");
            }
            let destination = self.dir.join(filename(&self.name, ordinal));
            let name = wide(&destination);
            let start = offset_of!(FILE_RENAME_INFO, FileName);
            let len = (start + name.len() * 2).max(size_of::<FILE_RENAME_INFO>());
            // The header is pointer-aligned and zeroed, so ReplaceIfExists is false.
            let mut buffer = vec![0usize; len.div_ceil(size_of::<usize>())];
            let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
            unsafe {
                (*info).FileNameLength = ((name.len() - 1) * 2) as u32;
                std::ptr::copy_nonoverlapping(
                    name.as_ptr(),
                    buffer.as_mut_ptr().cast::<u8>().add(start).cast(),
                    name.len(),
                );
                match SetFileInformationByHandle(
                    HANDLE(self.file.as_raw_handle()),
                    FileRenameInfo,
                    info.cast(),
                    len as u32,
                ) {
                    Ok(()) => {
                        self.complete = true;
                        return Ok(());
                    }
                    Err(e)
                        if e.code() == ERROR_ALREADY_EXISTS.to_hresult()
                            || e.code() == ERROR_FILE_EXISTS.to_hresult() => {}
                    Err(e)
                        if e.code() == ERROR_ACCESS_DENIED.to_hresult()
                            && fs::symlink_metadata(&destination).is_ok() => {}
                    Err(_) => return Err("broken"),
                }
            }
        }
        Err("busy")
    }
}
impl Drop for PartialFile {
    fn drop(&mut self) {
        if !self.complete {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                let _ = SetFileInformationByHandle(
                    HANDLE(self.file.as_raw_handle()),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                );
            }
        }
    }
}
