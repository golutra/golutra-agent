//! 调试导出与运行包共用的目录权限和持久化边界。

use super::ClientError;
use std::{fs, path::Path};

pub(super) fn create_private_dir(path: &Path) -> Result<(), ClientError> {
    fs::create_dir_all(path).map_err(|error| export_io(path, error))?;
    set_owner_only_dir(path)
}

#[cfg(unix)]
pub(super) fn set_owner_only_dir(path: &Path) -> Result<(), ClientError> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| export_io(path, error))
}

#[cfg(not(unix))]
pub(super) fn set_owner_only_dir(_path: &Path) -> Result<(), ClientError> {
    Ok(())
}

#[cfg(unix)]
pub(super) fn sync_directory(path: &Path) -> Result<(), ClientError> {
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| export_io(path, error))
}

#[cfg(unix)]
pub(super) fn sync_tree(root: &Path) -> Result<(), ClientError> {
    // 子目录先于父目录落盘，避免收集所有文件后再按路径深度排序。
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .contents_first(true)
    {
        let entry =
            entry.map_err(|error| ClientError::Io(format!("{}: {error}", root.display())))?;
        if entry.file_type().is_dir() {
            sync_directory(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn sync_directory(_path: &Path) -> Result<(), ClientError> {
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn sync_tree(_root: &Path) -> Result<(), ClientError> {
    Ok(())
}

pub(super) fn export_io(path: &Path, error: std::io::Error) -> ClientError {
    ClientError::Io(format!("{}: {error}", path.display()))
}
