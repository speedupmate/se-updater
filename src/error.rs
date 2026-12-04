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

    #[error("recurring setup probe failed to start php: {0}")]
    RecurringProbeStart(std::io::Error),

    #[error("recurring setup probe failed with exit code {code:?}: {stderr}")]
    RecurringProbeExit { code: Option<i32>, stderr: String },

    #[error("recurring runtime probe failed to start php: {0}")]
    RecurringRuntimeProbeStart(std::io::Error),

    #[error("recurring runtime probe failed with exit code {code:?}: {stderr}")]
    RecurringRuntimeProbeExit { code: Option<i32>, stderr: String },

    #[error("recurring profile json error for {path}: {source}")]
    RecurringProfileJson {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("invalid recurring profile {path}: {message}")]
    RecurringProfileInvalid { path: PathBuf, message: String },

    #[error("recurring executor cannot run handler: {0}")]
    RecurringExecutorUnsupported(String),

    #[error("recurring executor failed to start php: {0}")]
    RecurringExecutorStart(std::io::Error),

    #[error("recurring executor failed with exit code {code:?}: {stderr}")]
    RecurringExecutorExit { code: Option<i32>, stderr: String },

    #[error("selective executor cannot run: {0}")]
    SelectiveExecutorUnsupported(String),

    #[error("selective executor failed to start php: {0}")]
    SelectiveExecutorStart(std::io::Error),

    #[error("selective executor failed with exit code {code:?}: {stderr}")]
    SelectiveExecutorExit { code: Option<i32>, stderr: String },

    #[error("selective output template error: {0}")]
    SelectiveOutputTemplate(String),

    #[error("skip cache maintenance failed to start php: {0}")]
    CacheMaintenanceStart(std::io::Error),

    #[error("skip cache maintenance failed with exit code {code:?}: {stderr}")]
    CacheMaintenanceExit { code: Option<i32>, stderr: String },

    #[error("native command failed to start: {0}")]
    NativeStart(std::io::Error),

    #[error("native output stream failed: {0}")]
    NativeStream(std::io::Error),

    #[error("native output stream thread panicked")]
    NativeStreamThread,

    #[error("native command failed with exit code {0}")]
    NativeExit(i32),

    #[error("could not start config snapshot probe: {0}")]
    ConfigSnapshotStart(std::io::Error),

    #[error("config snapshot probe failed with exit code {code:?}: {stderr}")]
    ConfigSnapshotExit { code: Option<i32>, stderr: String },

    #[error("timed out after {seconds}s waiting for lock {path}")]
    LockTimeout { path: PathBuf, seconds: u64 },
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
