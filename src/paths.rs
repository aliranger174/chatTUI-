use std::path::{Path, PathBuf};

pub const APP_DIRECTORY_NAME: &str = ".chatTUI";

/// The app's shared per-user configuration and session directory.
pub fn app_data_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| app_data_dir_for(dirs.home_dir()))
}

fn app_data_dir_for(home: &Path) -> PathBuf {
    home.join(APP_DIRECTORY_NAME)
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
}
