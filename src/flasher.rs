// flasher.rs — re-exports from common for backward compatibility
//
// is_elevated() now lives in common.rs (shared with setup.rs).
// This file is kept so that `crate::flasher::is_elevated()` calls
// in main.rs continue to work without changing every call site.

pub use crate::common::is_elevated;
