//! sqlite-vec is linked statically, so its init function must be registered once
//! per process, before any connection opens.

use rusqlite::ffi::{sqlite3, sqlite3_api_routines, sqlite3_auto_extension};
use std::os::raw::{c_char, c_int};
use std::sync::Once;

static INIT: Once = Once::new();

pub fn load() {
    INIT.call_once(|| unsafe {
        sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(
                *mut sqlite3,
                *mut *mut c_char,
                *const sqlite3_api_routines,
            ) -> c_int,
        >(sqlite_vec::sqlite3_vec_init as *const ())));
    });
}

/// Little-endian f32 blob, the form vec0 reads.
pub fn vector_blob(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}
