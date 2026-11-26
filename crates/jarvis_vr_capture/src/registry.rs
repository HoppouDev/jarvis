//! Listing the layer for the Windows OpenXR loader, which finds implicit layers as
//! values under one registry key: the manifest path, set to 0 for enabled.

use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
	HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, RegCloseKey,
	RegCreateKeyExW, RegDeleteKeyValueW, RegSetValueExW,
};

/// Per user, so installing needs no administrator rights.
const KEY: &str = r"Software\Khronos\OpenXR\1\ApiLayers\Implicit";

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
	text.encode_wide().chain([0]).collect()
}

fn check(status: u32) -> std::io::Result<()> {
	match status {
		0 => Ok(()),
		code => Err(std::io::Error::from_raw_os_error(code as i32)),
	}
}

/// Lists `manifest` as an enabled implicit layer for this user.
pub fn list(manifest: &Path) -> std::io::Result<()> {
	let mut key: HKEY = std::ptr::null_mut();
	check(unsafe {
		RegCreateKeyExW(
			HKEY_CURRENT_USER,
			wide(KEY.as_ref()).as_ptr(),
			0,
			std::ptr::null(),
			REG_OPTION_NON_VOLATILE,
			KEY_SET_VALUE,
			std::ptr::null(),
			&mut key,
			std::ptr::null_mut(),
		)
	})?;
	let enabled: u32 = 0;
	let status = unsafe {
		RegSetValueExW(
			key,
			wide(manifest.as_os_str()).as_ptr(),
			0,
			REG_DWORD,
			(&raw const enabled).cast(),
			size_of::<u32>() as u32,
		)
	};
	unsafe { RegCloseKey(key) };
	check(status)
}

/// Removes `manifest` from the implicit layers, if it was listed.
pub fn unlist(manifest: &Path) -> std::io::Result<()> {
	let status = unsafe {
		RegDeleteKeyValueW(
			HKEY_CURRENT_USER,
			wide(KEY.as_ref()).as_ptr(),
			wide(manifest.as_os_str()).as_ptr(),
		)
	};
	if status == ERROR_FILE_NOT_FOUND {
		return Ok(());
	}
	check(status)
}
