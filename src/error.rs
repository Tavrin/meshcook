//! The error type: a message for a person.

use std::fmt;
use std::path::Path;

/// Why a command failed, as one sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

/// The result of everything that can fail here.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

macro_rules! from {
    ($($source:ty),*) => {$(
        impl From<$source> for Error {
            fn from(error: $source) -> Self {
                Self(error.to_string())
            }
        }
    )*};
}
from!(
    gltf_kit::Error,
    fbx_rs::Error,
    image::ImageError,
    meshoptimizer_rs::Error,
    serde_json::Error,
    std::io::Error
);

/// An error with a formatted message.
macro_rules! fail {
    ($($message:tt)*) => {
        $crate::error::Error(format!($($message)*))
    };
}
pub(crate) use fail;

/// Adds the file an error is about.
pub(crate) trait About<T> {
    /// Prefixes the message with `path`.
    fn about(self, path: &Path) -> Result<T>;
}

impl<T, E: fmt::Display> About<T> for Result<T, E> {
    fn about(self, path: &Path) -> Result<T> {
        self.map_err(|error| fail!("{}: {error}", path.display()))
    }
}
