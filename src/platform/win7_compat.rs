//! Windows 7 compatibility helpers.
//!
//! `GetSystemTimePreciseAsFileTime` was introduced in Windows 8 and Windows 7
//! does not export it. It reaches the binary as a side effect of the Win32
//! bindings: the module that carries `GetNativeSystemInfo` (and the CPU
//! topology calls the `sysinfo` dependency makes) also declares that function,
//! and Rust links object files as a unit, so using anything from that module
//! drags the Windows 8 import along.
//!
//! Note that this is not something this build introduced: the official
//! RustDesk 1.5.0 x64 `librustdesk.dll` imports the same symbol, which is why
//! upstream ships a separate 32-bit "Legacy" Windows build. See README for the
//! consequence for Windows 7.
//!
//! What is fixed here is the part that belongs to this crate: reading the
//! native system information without going through that module, so this file
//! contributes no Windows 8 import of its own.

use std::ffi::c_void;

/// The `SYSTEM_INFO` of Win32, reduced to the fields that are read.
///
/// The layout matches the Win32 structure: the union that holds the processor
/// architecture comes first, and `wProcessorArchitecture` is its first member.
#[repr(C)]
pub struct NativeSystemInfo {
    pub processor_architecture: u16,
    pub reserved: u16,
    pub page_size: u32,
    pub minimum_application_address: *mut c_void,
    pub maximum_application_address: *mut c_void,
    pub active_processor_mask: usize,
    pub number_of_processors: u32,
    pub processor_type: u32,
    pub allocation_granularity: u32,
    pub processor_level: u16,
    pub processor_revision: u16,
}

impl Default for NativeSystemInfo {
    fn default() -> Self {
        Self {
            processor_architecture: 0,
            reserved: 0,
            page_size: 0,
            minimum_application_address: std::ptr::null_mut(),
            maximum_application_address: std::ptr::null_mut(),
            active_processor_mask: 0,
            number_of_processors: 0,
            processor_type: 0,
            allocation_granularity: 0,
            processor_level: 0,
            processor_revision: 0,
        }
    }
}

extern "system" {
    fn GetNativeSystemInfo(lp_system_info: *mut NativeSystemInfo);
}

/// Read the native system information.
///
/// `GetNativeSystemInfo` has been in Windows since 2000, so declaring it here
/// costs nothing and keeps the winapi module - with its Windows 8 sibling
/// declaration - out of this crate's object files.
pub fn native_system_info() -> NativeSystemInfo {
    let mut info = NativeSystemInfo::default();
    unsafe { GetNativeSystemInfo(&mut info) };
    info
}
