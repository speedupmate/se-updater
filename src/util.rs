use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

pub fn normalize_path(path: &Path) -> String {
    let mut normalized = path.to_string_lossy().replace('\\', "/");
    while normalized.contains("//") {
        normalized = normalized.replace("//", "/");
    }
    normalized
}

pub fn relative_path(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_absolute_paths_without_double_prefix() {
        assert_eq!(
            normalize_path(Path::new("/var/www/application")),
            "/var/www/application"
        );
    }

    #[test]
    fn normalizes_relative_paths() {
        assert_eq!(
            normalize_path(Path::new("app/code/Vendor/Module")),
            "app/code/Vendor/Module"
        );
    }
}
