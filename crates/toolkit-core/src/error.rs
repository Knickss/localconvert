use thiserror::Error;

use crate::formats::DocFormat;

#[derive(Debug, Error)]
pub enum ToolkitError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Unsupported or unrecognized document format")]
    UnsupportedFormat,

    #[error("Conversion from {source_format} to {target_format} is not supported")]
    UnsupportedConversion {
        source_format: DocFormat,
        target_format: DocFormat,
    },

    #[error("No reader registered for format {0}")]
    MissingReader(DocFormat),

    #[error("No writer registered for format {0}")]
    MissingWriter(DocFormat),

    #[error("Cannot register a writer for input-only format {0}")]
    CannotRegisterInputOnlyWriter(DocFormat),

    #[error("Malformed {format} document: {reason}")]
    MalformedDocument { format: DocFormat, reason: String },

    #[error("The PDF document is encrypted or password-protected")]
    EncryptedPdf,

    #[error("The PDF appears to be scanned or image-only with no extractable text layer")]
    ScannedPdfNoTextLayer,

    #[error("Operation canceled")]
    Canceled,

    #[error("Cannot open platform URI directly inside toolkit-core: {0}")]
    UnresolvedPlatformUri(String),
}

pub type ToolkitResult<T> = Result<T, ToolkitError>;
