pub mod package_json;

// The lock-file vocabulary lives in `crate::installed`; re-exported here for
// callers that still import it from the parsers.
pub use crate::installed::{LockContext, LockfileType};
pub use package_json::{PackageJsonParser, Unchecked, UncheckedClass};
