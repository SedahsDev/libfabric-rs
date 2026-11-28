// (C) Copyright 2026 SedahsDev / libfabric-rs contributors.
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Error type for libfabric calls.

use std::ffi::CStr;
use std::fmt;

/// A libfabric error: the negative return value of a `fi_*` call
/// (libfabric encodes errors as negative errno values; `-FI_ENODATA`
/// style). Use [`Error::message`] for the human-readable string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Error(pub i32);

impl Error {
    /// The error message from `fi_strerror`, or a formatted errno fallback
    /// for values `fi_strerror` does not know.
    pub fn message(&self) -> String {
        // SAFETY: fi_strerror returns either NULL or a NUL-terminated
        // static string owned by libfabric; CStr::from_ptr only reads it.
        let s = unsafe { fi_sys::bindings::fi_strerror(self.0) };
        if s.is_null() {
            format!("libfabric error {}", self.0)
        } else {
            // SAFETY: same as above; the bytes up to the NUL are valid.
            unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message(), self.0)
    }
}

impl std::error::Error for Error {}

/// Convert a libfabric return code into a `Result`: zero is `Ok(())`,
/// any negative value is `Err(Error(rc))`. Positive values are progress
/// counts in some libfabric calls and must not flow through here; such
/// calls get their own wrappers that return the count.
pub(crate) fn check(rc: i32) -> Result<(), Error> {
    if rc == 0 {
        Ok(())
    } else if rc < 0 {
        Err(Error(rc))
    } else {
        panic!("libfabric returned positive progress count {rc} where a status was expected");
    }
}
