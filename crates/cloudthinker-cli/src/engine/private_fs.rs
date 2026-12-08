use std::fs::{self, File, OpenOptions, symlink_metadata};
use std::io::{self, Write};
use std::path::Path;

use serde::Serialize;
use uuid::Uuid;

pub fn open_nofollow(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed());
    }
    options.open(path)
}

pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to use symlink output directory {}",
                path.display()
            ),
        )),
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("output path is not a directory: {}", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path)?;
            let metadata = symlink_metadata(path)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing unsafe output directory {}", path.display()),
                ));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub fn create_private_dir(path: &Path) -> Result<(), String> {
    ensure_private_dir(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, fchmod, open};
        let dir_fd = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        fchmod(&dir_fd, Mode::from_raw_mode(0o700))
            .map_err(|error| format!("cannot secure {}: {error}", path.display()))?;
    }
    Ok(())
}

pub fn open_private_file(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    open_nofollow(&mut options, path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))
}

pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "refusing to write through symlink {}",
                path.display()
            ));
        }
        Ok(metadata) if metadata.is_file() => {
            options.truncate(true);
        }
        Ok(_) => return Err(format!("output path is not a file: {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            options.create_new(true);
        }
        Err(error) => return Err(error.to_string()),
    }
    let mut file = open_nofollow(&mut options, path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    file.write_all(bytes).map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())
}

pub fn write_private_file_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if path.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        create_private_dir(parent)?;
    }
    #[cfg(unix)]
    {
        use rustix::fs::{
            AtFlags, FileType, Mode, OFlags, fchmod, open, openat, renameat, statat, unlinkat,
        };
        let file_name = path
            .file_name()
            .ok_or_else(|| format!("invalid output path: {}", path.display()))?;
        let dir_fd = open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| format!("cannot open {}: {error}", parent.display()))?;
        match statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
                return Err(format!(
                    "refusing to write through symlink {}",
                    path.display()
                ));
            }
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile => {
                return Err(format!("output path is not a file: {}", path.display()));
            }
            Ok(_) => {}
            Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        }
        let temp_name = format!(".{}.tmp-{}", file_name.to_string_lossy(), Uuid::new_v4());
        let temp_fd = openat(
            &dir_fd,
            &temp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|error| {
            format!(
                "cannot create temporary file for {}: {error}",
                path.display()
            )
        })?;
        let mut file = File::from(temp_fd);
        let write_result = fchmod(&file, Mode::from_raw_mode(0o600))
            .map_err(io::Error::from)
            .and_then(|()| file.write_all(content))
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write_result {
            let _ = unlinkat(&dir_fd, &temp_name, AtFlags::empty());
            return Err(format!("cannot write {}: {error}", path.display()));
        }
        match statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::Symlink => {
                let _ = unlinkat(&dir_fd, &temp_name, AtFlags::empty());
                return Err(format!(
                    "refusing to write through symlink {}",
                    path.display()
                ));
            }
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile => {
                let _ = unlinkat(&dir_fd, &temp_name, AtFlags::empty());
                return Err(format!("output path is not a file: {}", path.display()));
            }
            Ok(_) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => {
                let _ = unlinkat(&dir_fd, &temp_name, AtFlags::empty());
                return Err(format!("cannot inspect {}: {error}", path.display()));
            }
        }
        if let Err(error) = renameat(&dir_fd, &temp_name, &dir_fd, file_name) {
            let _ = unlinkat(&dir_fd, &temp_name, AtFlags::empty());
            return Err(format!("cannot install {}: {error}", path.display()));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        match symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "refusing to write through symlink {}",
                    path.display()
                ));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(format!("output path is not a file: {}", path.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
        }
        let temporary = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        let mut file = open_nofollow(&mut options, &temporary)
            .map_err(|error| format!("cannot open {}: {error}", temporary.display()))?;
        let write_result = file.write_all(content).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(format!("cannot write {}: {error}", temporary.display()));
        }
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(format!("cannot install {}: {error}", path.display()));
        }
        Ok(())
    }
}

pub fn write_private_json_file<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    write_private_file(path, &bytes)
}
