use anyhow::{Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const APP_DIRECTORY_NAME: &str = ".chatTUI";

/// The app's shared per-user configuration and session directory.
pub fn app_data_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| app_data_dir_for(dirs.home_dir()))
}

fn app_data_dir_for(home: &Path) -> PathBuf {
    home.join(APP_DIRECTORY_NAME)
}

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with `data` so a crash never leaves a half-written file:
/// write a unique temporary file in the same directory (mode 0600 when new,
/// the old file's permissions otherwise), sync it, rename it over `path`,
/// then sync the directory. Missing parent directories are created.
pub fn write_atomically(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("file");
    let temporary = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).context("creating temporary file")?;
    let written = (|| -> Result<()> {
        if let Ok(metadata) = fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(data).context("writing temporary file")?;
        file.sync_all().context("syncing temporary file")?;
        drop(file);
        fs::rename(&temporary, path).context("replacing file")?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all().context("syncing directory")?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_data_directory_is_rooted_directly_in_home() {
        assert_eq!(
            app_data_dir_for(Path::new("/home/test")),
            PathBuf::from("/home/test/.chatTUI")
        );
    }

    #[test]
    fn write_atomically_replaces_the_file_and_leaves_no_temporary_behind() {
        let root = std::env::temp_dir().join(format!("chat-tui-atomic-{}", std::process::id()));
        let path = root.join("nested").join("data.json");
        write_atomically(&path, b"first").unwrap();
        write_atomically(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
