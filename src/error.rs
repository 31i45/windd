// error.rs — typed error enum for windd
//
// Replaces the pervasive `Result<T, String>` with a typed error that:
//   1. Preserves the underlying error chain (#[source])
//   2. Categorizes errors for programmatic handling
//   3. Produces identical user-facing messages via Display
//
// setup.rs keeps Result<T, String> — it's a separate binary with simpler needs.

use std::fmt;
use std::io;

/// The unified error type for all windd operations.
#[derive(Debug)]
pub enum DdError {
    /// Argument parsing error (user input, no OS error).
    /// Display: "{prog}: {msg}"
    Argument { prog: String, msg: String },

    /// Failed to open a file or device for reading/writing.
    /// Display: "{prog}: failed to open '{path}': {source}"
    Open { prog: String, path: String, source: io::Error },

    /// Failed to read from input.
    /// Display: "{prog}: failed to read '{path}': {source}"
    Read { prog: String, path: String, source: io::Error },

    /// Failed to write to output.
    /// Display: "{prog}: writing to '{path}': {source}"
    Write { prog: String, path: String, source: io::Error },

    /// Failed to seek on a device or file.
    /// Display: "{prog}: failed to seek '{path}': {source}"
    Seek { prog: String, path: String, source: io::Error },

    /// Failed to flush or close output.
    /// Display: "{prog}: closing output file '{path}': {source}"
    Close { prog: String, path: String, source: io::Error },

    /// Volume lock or dismount failure.
    /// Display: "{msg}"
    VolumeLock { msg: String },

    /// Device path resolution failure.
    /// Display: "{msg}"
    PathResolve { msg: String },

    /// Verification error (--verify extension).
    /// Display varies by kind:
    ///   MissingIf  → "cannot verify without if="
    ///   MissingOf  → "cannot verify without of="
    ///   NotDevice   → "--verify only supports device targets"
    ///   ReadInput   → "verify: failed to read '{path}': {source}"
    ///   ReadTarget  → "verify: failed to read '{path}': {source}"
    ///   ShortRead   → "verify: short read at offset {offset}: expected {expected}, got {got}"
    ///   Mismatch    → "verify failed: offset 0x{offset:X}: expected 0x{expected:02X}, got 0x{got:02X}"
    Verify(VerifyError),

    /// Decompression error (--decompress extension).
    /// Display: "{msg}"
    Decompress { msg: String },

    /// System query failure (PowerShell/WMI in drive.rs).
    /// Display: "{msg}"
    SystemQuery { msg: String },

    /// Platform not supported.
    /// Display: "windd requires Windows"
    UnsupportedPlatform,

    /// Generic error with a pre-formatted message.
    /// Used for cases that don't fit neatly into other variants.
    /// Display: "{msg}"
    Other { msg: String },
}

#[derive(Debug)]
pub enum VerifyError {
    MissingIf,
    MissingOf,
    NotDevice,
    ReadInput { path: String, source: io::Error },
    ReadTarget { path: String, source: io::Error },
    ShortRead { offset: u64, expected: usize, got: usize },
    Mismatch { offset: u64, expected: u8, got: u8 },
}

impl fmt::Display for DdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DdError::Argument { prog, msg } => write!(f, "{}: {}", prog, msg),
            DdError::Open { prog, path, source } => write!(f, "{}: failed to open '{}': {}", prog, path, source),
            DdError::Read { prog, path, source } => write!(f, "{}: failed to read '{}': {}", prog, path, source),
            DdError::Write { prog, path, source } => write!(f, "{}: writing to '{}': {}", prog, path, source),
            DdError::Seek { prog, path, source } => write!(f, "{}: failed to seek '{}': {}", prog, path, source),
            DdError::Close { prog, path, source } => write!(f, "{}: closing output file '{}': {}", prog, path, source),
            DdError::VolumeLock { msg } => write!(f, "{}", msg),
            DdError::PathResolve { msg } => write!(f, "{}", msg),
            DdError::Verify(v) => fmt::Display::fmt(v, f),
            DdError::Decompress { msg } => write!(f, "{}", msg),
            DdError::SystemQuery { msg } => write!(f, "{}", msg),
            DdError::UnsupportedPlatform => write!(f, "windd requires Windows"),
            DdError::Other { msg } => write!(f, "{}", msg),
        }
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VerifyError::MissingIf => write!(f, "cannot verify without if="),
            VerifyError::MissingOf => write!(f, "cannot verify without of="),
            VerifyError::NotDevice => write!(f, "--verify only supports device targets"),
            VerifyError::ReadInput { path, source } => write!(f, "verify: failed to read '{}': {}", path, source),
            VerifyError::ReadTarget { path, source } => write!(f, "verify: failed to read '{}': {}", path, source),
            VerifyError::ShortRead { offset, expected, got } => write!(f, "verify: short read at offset {}: expected {}, got {}", offset, expected, got),
            VerifyError::Mismatch { offset, expected, got } => write!(f, "verify failed: offset 0x{:X}: expected 0x{:02X}, got 0x{:02X}", offset, expected, got),
        }
    }
}

impl std::error::Error for DdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DdError::Open { source, .. } => Some(source),
            DdError::Read { source, .. } => Some(source),
            DdError::Write { source, .. } => Some(source),
            DdError::Seek { source, .. } => Some(source),
            DdError::Close { source, .. } => Some(source),
            DdError::Verify(VerifyError::ReadInput { source, .. }) => Some(source),
            DdError::Verify(VerifyError::ReadTarget { source, .. }) => Some(source),
            _ => None,
        }
    }
}

// ===== From<io::Error> conversions =====
//
// These make `?` work naturally when an io::Error needs to become a DdError.
// The caller specifies which variant via the context method.

impl From<io::Error> for DdError {
    fn from(e: io::Error) -> Self {
        // Fallback: wrap as Other.  In practice, callers should use
        // .map_err(|e| DdError::Read { ... }) to provide context.
        DdError::Other { msg: e.to_string() }
    }
}

// ===== Context trait for ergonomic error conversion =====
//
// Instead of:  .map_err(|e| DdError::Open { prog: prog.into(), path: path.into(), source: e })?
// Write:       .map_err(|e| DdError::Open { prog: prog.to_string(), path: path.to_string(), source: e })?
//
// No trait needed — direct construction is clear enough for this codebase size.

// ===== From<String> for DdError =====
//
// Bridge that lets internal modules keep `Result<T, String>` while top-level
// functions return `Result<T, DdError>`. The `?` operator auto-converts via
// this impl.  String errors map to DdError::Other (pre-formatted message).

impl From<String> for DdError {
    fn from(msg: String) -> Self {
        DdError::Other { msg }
    }
}

// ===== Bridge: DdError → io::Error (for Read/Write/Seek trait impls) =====

impl From<DdError> for io::Error {
    fn from(e: DdError) -> Self {
        io::Error::new(io::ErrorKind::Other, e.to_string())
    }
}
