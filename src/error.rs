use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a Magento root: expected {0}")]
    NotMagentoRoot(PathBuf),

    #[error("io error for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("db probe failed to start php: {0}")]
    DbProbeStart(std::io::Error),

    #[error("db probe failed with exit code {code:?}: {stderr}")]
    DbProbeExit { code: Option<i32>, stderr: String },

    #[error("native command failed to start: {0}")]
    NativeStart(std::io::Error),

    #[error("native command failed with exit code {0}")]
    NativeExit(i32),
}

pub type Result<T> = std::result::Result<T, Error>;

pub trait IoContext<T> {
    fn with_path(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn with_path(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.into(),
            source,
        })
    }
}
