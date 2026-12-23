use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Seek, Write},
    path::Path,
    sync::{Arc, OnceLock},
};
use tokio_util::sync::CancellationToken;

// Keep staging in the existing private part directory. Old individual parts remain resumable.
pub async fn create(path: &Path, total: u64) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        // Unwritten sparse files hold no committed bytes; the first checkpoint syncs data.
        create_sparse(&path, total).map(|_| ())
    })
    .await
    .map_err(io::Error::other)?
}

/// A new private file of `total` bytes whose unwritten ranges take no space
/// where the file system allows it.
fn create_sparse(path: &Path, total: u64) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            System::{Ioctl::FSCTL_SET_SPARSE, IO::DeviceIoControl},
        };
        let mut returned = 0;
        // Unsupported filesystems retain normal allocation; creation still never overwrites.
        let _ = unsafe {
            DeviceIoControl(
                HANDLE(file.as_raw_handle()),
                FSCTL_SET_SPARSE,
                None,
                0,
                None,
                0,
                Some(&mut returned),
                None,
            )
        };
    }
    if let Err(error) = file.set_len(total) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

/// Moves a transfer's staging folder to `wanted`, beside its file. On one
/// volume this is a rename. Across volumes the files are copied into a hidden
/// sibling, unwritten ranges left as holes, and synced; that sibling becomes
/// `wanted` in one rename. After a copy, the caller keeps the source until
/// the catalog records the new location. Returns whether anything moved.
pub async fn relocate(
    current: &Path,
    wanted: &Path,
    cancel: &CancellationToken,
) -> io::Result<bool> {
    if !tokio::fs::try_exists(current).await? {
        return Ok(false);
    }
    match tokio::fs::symlink_metadata(wanted).await {
        Ok(_)
            if tokio::fs::canonicalize(current).await?
                == tokio::fs::canonicalize(wanted).await? =>
        {
            // The same folder named another way (letter case, `..`, a link).
            return Ok(false);
        }
        Ok(metadata) if metadata.is_dir() => {
            // A previous move can leave an older copy at this destination.
            // The catalog's current stage owns the latest checkpoints.
            let mut name = wanted.file_name().unwrap_or_default().to_owned();
            name.push(format!(".incompatible-{}", uuid::Uuid::new_v4()));
            tokio::fs::rename(wanted, wanted.with_file_name(name)).await?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Staging destination is not a directory",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(folder) = wanted.parent() {
        tokio::fs::create_dir_all(folder).await?;
    }
    if tokio::fs::rename(current, wanted).await.is_ok() {
        return Ok(true);
    }
    let mut name = wanted.file_name().unwrap_or_default().to_owned();
    name.push(".moving");
    let copy = wanted.with_file_name(name);
    let _ = tokio::fs::remove_dir_all(&copy).await;
    let (from, to, token) = (current.to_owned(), copy.clone(), cancel.clone());
    let copied = tokio::task::spawn_blocking(move || copy_tree(&from, &to, &token))
        .await
        .map_err(io::Error::other)?;
    if let Err(error) = copied {
        let _ = tokio::fs::remove_dir_all(&copy).await;
        return Err(error);
    }
    tokio::fs::rename(&copy, wanted).await?;
    Ok(true)
}

/// Removes what a download left beside its staging folder `stage`: a copy a
/// move never finished (`.moving`) and folders set aside when its source or
/// file changed (`.incompatible-<uuid>`, `.previous-source-<uuid>`). A resume
/// never reads any of them, and `stage` itself stays.
pub async fn remove_leftovers(stage: &Path) {
    let (Some(folder), Some(name)) = (stage.parent(), stage.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    #[cfg(windows)]
    {
        let folder = folder.to_owned();
        let name = name.to_owned();
        let _ = tokio::task::spawn_blocking(move || remove_leftovers_windows(&folder, &name)).await;
        return;
    }
    #[cfg(not(windows))]
    {
        let Ok(mut entries) = tokio::fs::read_dir(folder).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let entry_name = entry.file_name();
            if is_leftover_name(&name, entry_name.to_str())
                && entry.file_type().await.is_ok_and(|t| t.is_dir())
            {
                let _ = tokio::fs::remove_dir_all(entry.path()).await;
            }
        }
    }
}

fn is_leftover_name(stage_name: &str, entry_name: Option<&str>) -> bool {
    let Some(rest) = entry_name.and_then(|n| n.strip_prefix(stage_name)) else {
        return false;
    };
    let set_aside = rest
        .strip_prefix(".incompatible-")
        .or_else(|| rest.strip_prefix(".previous-source-"))
        .is_some_and(|nonce| uuid::Uuid::parse_str(nonce).is_ok());
    rest == ".moving" || set_aside
}

#[cfg(windows)]
fn remove_leftovers_windows(folder: &Path, stage_name: &str) {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{
            FindClose, FindFirstFileW, FindNextFileW, FILE_ATTRIBUTE_DIRECTORY, WIN32_FIND_DATAW,
        },
    };
    let pattern = folder.join(format!("{stage_name}.*"));
    let wide: Vec<u16> = pattern.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut data = WIN32_FIND_DATAW::default();
    let handle = match unsafe { FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data) } {
        Ok(handle) => handle,
        Err(_) => return,
    };
    struct SearchGuard(windows::Win32::Foundation::HANDLE);
    impl Drop for SearchGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FindClose(self.0);
            }
        }
    }
    let _guard = SearchGuard(handle);
    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(data.cFileName.len());
        let entry_name = std::ffi::OsString::from_wide(&data.cFileName[..len]);
        let is_dir = (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        if is_dir && is_leftover_name(stage_name, entry_name.to_str()) {
            let _ = std::fs::remove_dir_all(folder.join(entry_name));
        }
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            break;
        }
    }
}

fn copy_tree(from: &Path, to: &Path, cancel: &CancellationToken) -> io::Result<()> {
    crate::platform::staging_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, cancel)?;
        } else if kind.is_file() {
            let mut input = std::fs::File::open(entry.path())?;
            let mut output = create_sparse(&target, input.metadata()?.len())?;
            let mut buffer = vec![0; 1024 * 1024];
            let mut offset = 0;
            loop {
                if cancel.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let read = match input.read(&mut buffer) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if read == 0 {
                    break;
                }
                // A range never downloaded reads as zeros; leave it a hole.
                if buffer[..read].iter().any(|&byte| byte != 0) {
                    output.seek(io::SeekFrom::Start(offset))?;
                    output.write_all(&buffer[..read])?;
                }
                offset += read as u64;
            }
            output.sync_all()?;
        }
    }
    Ok(())
}

pub async fn allocated(path: &Path) -> io::Result<u64> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(std::fs::metadata(path)?.blocks().saturating_mul(512))
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::{
                Foundation::HANDLE,
                Storage::FileSystem::{
                    FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
                },
            };
            let file = std::fs::File::open(path)?;
            let mut info = FILE_STANDARD_INFO::default();
            unsafe {
                GetFileInformationByHandleEx(
                    HANDLE(file.as_raw_handle()),
                    FileStandardInfo,
                    (&mut info as *mut FILE_STANDARD_INFO).cast(),
                    std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
                )
            }
            .map_err(io::Error::other)?;
            Ok(info.AllocationSize.max(0) as u64)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(std::fs::metadata(path)?.len())
        }
    })
    .await
    .map_err(io::Error::other)?
}

// Bounded across downloads so checking many resumed ranges cannot exhaust memory or disk threads.
pub async fn prefix_hasher(
    path: &Path,
    start: u64,
    length: u64,
    cancel: &CancellationToken,
) -> io::Result<Sha256> {
    // There is nothing to validate on a fresh range. In particular, do not queue a
    // blocking reader or open the shared staging file for every empty prefix.
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if length == 0 {
        return Ok(Sha256::new());
    }
    static BUDGET: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let permit = tokio::select! {
        permit = BUDGET
            .get_or_init(|| {
                let slots = std::thread::available_parallelism()
                    .map_or(4, |cores| cores.get())
                    .clamp(4, 16);
                Arc::new(tokio::sync::Semaphore::new(slots))
            })
            .clone()
            .acquire_owned() => permit.map_err(io::Error::other)?,
        _ = cancel.cancelled() => return Err(io::ErrorKind::Interrupted.into()),
    };
    let path = path.to_owned();
    let cancel = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        // A dropped async caller does not stop spawn_blocking. Keep its budget
        // owned by the actual disk reader, rather than releasing it prematurely.
        let _permit = permit;
        let _verification_lane = crate::integrity::verification_lane(&cancel)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_SEQUENTIAL_SCAN.0);
        }
        let mut file = options.open(path)?;
        file.seek(io::SeekFrom::Start(start))?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 512 * 1024];
        let mut remaining = length;
        while remaining > 0 {
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let wanted = remaining.min(buffer.len() as u64) as usize;
            let read = match file.read(&mut buffer[..wanted]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            hash.update(&buffer[..read]);
            remaining -= read as u64;
        }
        Ok(hash)
    })
    .await
    .map_err(io::Error::other)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn relocated_staging_keeps_its_bytes_and_leaves_holes_unwritten() {
        let root = std::env::temp_dir().join(format!("relocate-{}", uuid::Uuid::new_v4()));
        let current = root.join("app-data").join("parts");
        std::fs::create_dir_all(current.join("nested")).unwrap();
        let mut part = vec![0u8; 4 * 1024 * 1024];
        part[..1024].fill(7);
        part[3 * 1024 * 1024..3 * 1024 * 1024 + 10].fill(9);
        std::fs::write(current.join("0.part"), &part).unwrap();
        std::fs::write(current.join("nested").join("transfer.json"), b"{}").unwrap();
        let cancel = CancellationToken::new();

        // Across volumes: a hidden copy that becomes the folder in one rename.
        let copied = root.join("downloads").join(".fetchrail-copied");
        let moving = root.join("downloads").join(".fetchrail-copied.moving");
        std::fs::create_dir_all(copied.parent().unwrap()).unwrap();
        tokio::task::spawn_blocking({
            let (from, to, cancel) = (current.clone(), moving.clone(), cancel.clone());
            move || copy_tree(&from, &to, &cancel)
        })
        .await
        .unwrap()
        .unwrap();
        std::fs::rename(&moving, &copied).unwrap();
        assert_eq!(std::fs::read(copied.join("0.part")).unwrap(), part);
        assert_eq!(
            std::fs::read(copied.join("nested").join("transfer.json")).unwrap(),
            b"{}"
        );
        assert!(allocated(&copied.join("0.part")).await.unwrap() < part.len() as u64);

        // A leftover target cannot override newer progress at the current stage.
        std::fs::write(copied.join("0.part"), b"outdated").unwrap();
        assert!(relocate(&current, &copied, &cancel).await.unwrap());
        assert!(!current.exists());
        assert_eq!(std::fs::read(copied.join("0.part")).unwrap(), part);

        // On one volume the folder is renamed; nothing to move is not an error.
        let wanted = root.join("other").join(".fetchrail-renamed");
        assert!(relocate(&copied, &wanted, &cancel).await.unwrap());
        assert!(!copied.exists() && wanted.join("0.part").exists());
        assert!(!relocate(&copied, &wanted, &cancel).await.unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    // A folder named another way (letter case on Windows, `..`, a link) can be
    // the folder the parts are already in. It is not a finished copy to keep
    // while removing the old one: that would remove the only copy.
    #[tokio::test]
    async fn relocating_to_the_same_folder_by_another_name_keeps_the_parts() {
        let root = std::env::temp_dir().join(format!("relocate-alias-{}", uuid::Uuid::new_v4()));
        let current = root.join("Downloads").join(".fetchrail-x");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("0.part"), b"parts").unwrap();
        let cancel = CancellationToken::new();
        let mut aliases = vec![root
            .join("Downloads")
            .join("..")
            .join("Downloads")
            .join(".fetchrail-x")];
        if cfg!(windows) {
            aliases.push(root.join("DOWNLOADS").join(".fetchrail-x"));
        }
        for alias in aliases {
            assert!(!relocate(&current, &alias, &cancel).await.unwrap());
            assert_eq!(std::fs::read(current.join("0.part")).unwrap(), b"parts");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    // A move that never finished, and folders set aside when the source or the
    // file changed, hold nothing a resume reads. Only this download's go.
    #[tokio::test]
    async fn leftovers_beside_a_staging_folder_are_removed() {
        let root = std::env::temp_dir().join(format!("leftovers-{}", uuid::Uuid::new_v4()));
        let stage = root.join(format!(".fetchrail-{}", uuid::Uuid::new_v4()));
        let name = stage.file_name().unwrap().to_str().unwrap().to_owned();
        let other = format!(".fetchrail-{}.moving", uuid::Uuid::new_v4());
        let gone = [
            format!("{name}.moving"),
            format!("{name}.incompatible-{}", uuid::Uuid::new_v4()),
            format!("{name}.previous-source-{}", uuid::Uuid::new_v4()),
        ];
        let kept = [other, format!("{name}.incompatible-notes"), name.clone()];
        for folder in gone.iter().chain(&kept) {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("0.part"), b"x").unwrap();
        }
        std::fs::write(root.join(format!("{name}.moving.zip")), b"user file").unwrap();

        remove_leftovers(&stage).await;
        assert!(gone.iter().all(|folder| !root.join(folder).exists()));
        assert!(kept
            .iter()
            .all(|folder| root.join(folder).join("0.part").exists()));
        assert!(root.join(format!("{name}.moving.zip")).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Set FETCHRAIL_TEST_OTHER_VOLUME to a folder on another drive than TEMP.
    #[tokio::test]
    #[ignore = "needs a second drive"]
    async fn relocation_across_drives_preserves_the_source_until_catalog_ack() {
        let Ok(other) = std::env::var("FETCHRAIL_TEST_OTHER_VOLUME") else {
            return;
        };
        let id = uuid::Uuid::new_v4();
        let current = std::env::temp_dir().join(format!("relocate-from-{id}"));
        let wanted = Path::new(&other).join(format!(".fetchrail-{id}"));
        std::fs::create_dir_all(&current).unwrap();
        let mut part = vec![0u8; 8 * 1024 * 1024];
        part[5 * 1024 * 1024..5 * 1024 * 1024 + 3].fill(1);
        std::fs::write(current.join("0.part"), &part).unwrap();
        assert!(relocate(&current, &wanted, &CancellationToken::new())
            .await
            .unwrap());
        assert_eq!(std::fs::read(current.join("0.part")).unwrap(), part);
        assert_eq!(std::fs::read(wanted.join("0.part")).unwrap(), part);
        assert!(allocated(&wanted.join("0.part")).await.unwrap() < part.len() as u64);
        std::fs::remove_dir_all(wanted).unwrap();
        std::fs::remove_dir_all(current).unwrap();
    }

    #[tokio::test]
    async fn failed_allocation_leaves_no_file_to_block_retry() {
        let root = std::env::temp_dir().join(format!("allocation-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("0.part");
        assert!(create(&path, u64::MAX).await.is_err());
        assert!(!path.exists());
        create(&path, 1024).await.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 1024);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn empty_prefix_needs_no_disk_access_but_honors_cancellation() {
        let missing = std::env::temp_dir().join(format!("missing-prefix-{}", uuid::Uuid::new_v4()));
        let cancel = CancellationToken::new();
        assert_eq!(
            format!(
                "{:x}",
                prefix_hasher(&missing, u64::MAX, 0, &cancel)
                    .await
                    .unwrap()
                    .finalize()
            ),
            format!("{:x}", Sha256::digest([]))
        );
        cancel.cancel();
        assert_eq!(
            prefix_hasher(&missing, 0, 0, &cancel)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[tokio::test]
    async fn nonempty_prefix_revalidates_bytes_and_rejects_short_reads() {
        let path = std::env::temp_dir().join(format!("prefix-proof-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"0123456789").unwrap();
        let cancel = CancellationToken::new();
        let before = prefix_hasher(&path, 2, 4, &cancel).await.unwrap();
        assert_eq!(
            format!("{:x}", before.finalize()),
            format!("{:x}", Sha256::digest(b"2345"))
        );
        std::fs::write(&path, b"01xxxx6789").unwrap();
        let after = prefix_hasher(&path, 2, 4, &cancel).await.unwrap();
        assert_eq!(
            format!("{:x}", after.finalize()),
            format!("{:x}", Sha256::digest(b"xxxx"))
        );
        assert_eq!(
            prefix_hasher(&path, 8, 4, &cancel)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        std::fs::remove_file(path).unwrap();
    }
}
