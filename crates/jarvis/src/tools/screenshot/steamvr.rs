//! Screenshots through SteamVR, for VRChat running on SteamVR's OpenVR (the usual
//! setup on Windows), where the OpenXR capture layer never loads: SteamVR's
//! compositor writes a preview of what the user sees.
//!
//! OpenVR has one connection per process, and shutting it down ends it for
//! everyone, so this never connects or disconnects: it uses the connection the
//! host made (poibox connects while SteamVR runs). Without one, it reports that
//! and the screenshot falls back to VRChat's window.

use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use openvr_sys as sys;

/// VRChat's SteamVR application key.
const VRCHAT: &str = "steam.app.438100";

/// The preview SteamVR's compositor saves of what the user sees in VRChat. Blocks
/// for up to a few seconds while it is written.
pub(crate) fn screenshot() -> Result<image::RgbaImage, String> {
	// xrizer's compositor stubs (GetCurrentSceneFocusProcess) panic, and the panic
	// later aborts the host when it shuts OpenVR down.
	if !native_steamvr() {
		return Err("SteamVR's compositor isn't running (xrizer or no runtime).".to_owned());
	}
	let compositor: &sys::VR_IVRCompositor_FnTable = interface(sys::IVRCompositor_Version)?;
	let applications: &sys::VR_IVRApplications_FnTable = interface(sys::IVRApplications_Version)?;
	let screenshots: &sys::VR_IVRScreenshots_FnTable = interface(sys::IVRScreenshots_Version)?;
	// Only VRChat's scene: otherwise this would show SteamVR Home while VRChat
	// runs on the desktop.
	let scene = compositor
		.GetCurrentSceneFocusProcess
		.map(|focus| unsafe { focus() })
		.unwrap_or(0);
	let key = app_key(applications, scene);
	if key.as_deref() != Some(VRCHAT) {
		return Err("SteamVR isn't showing VRChat.".to_owned());
	}
	let dir = std::env::temp_dir().join(format!("jarvis-steamvr-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
	let result = take(screenshots, &dir);
	let _ = std::fs::remove_dir_all(&dir);
	result
}

/// Asks the compositor for a stereo screenshot into `dir` and reads its preview.
fn take(
	screenshots: &sys::VR_IVRScreenshots_FnTable,
	dir: &Path,
) -> Result<image::RgbaImage, String> {
	let path = |name: &str| CString::new(dir.join(name).to_string_lossy().into_owned());
	let (preview, stereo) = (
		path("preview").map_err(|e| e.to_string())?,
		path("stereo").map_err(|e| e.to_string())?,
	);
	let take = screenshots
		.TakeStereoScreenshot
		.ok_or("SteamVR can't take screenshots.")?;
	let mut handle: sys::ScreenshotHandle_t = 0;
	// SAFETY: the names are NUL-terminated and outlive the call, which only reads them.
	let error = unsafe {
		take(
			&mut handle,
			preview.as_ptr().cast_mut(),
			stereo.as_ptr().cast_mut(),
		)
	};
	if error != sys::EVRScreenshotError_VRScreenshotError_None {
		return Err(format!(
			"SteamVR couldn't take a screenshot (error {error})."
		));
	}
	// The file the compositor names, with the extension it chose; it may still be
	// being written, so it's read once it decodes.
	let written = filename(screenshots, handle).unwrap_or_else(|| dir.join("preview.png"));
	let started = Instant::now();
	while started.elapsed() < Duration::from_secs(3) {
		if let Ok(image) = image::open(&written) {
			return Ok(image.to_rgba8());
		}
		std::thread::sleep(Duration::from_millis(50));
	}
	Err("SteamVR's screenshot didn't arrive.".to_owned())
}

fn filename(
	screenshots: &sys::VR_IVRScreenshots_FnTable,
	handle: sys::ScreenshotHandle_t,
) -> Option<PathBuf> {
	let get = screenshots.GetScreenshotPropertyFilename?;
	let mut buffer = [0 as c_char; 1024];
	let mut error = 0;
	// SAFETY: the buffer's length is passed with it.
	let length = unsafe {
		get(
			handle,
			sys::EVRScreenshotPropertyFilenames_VRScreenshotPropertyFilenames_Preview,
			buffer.as_mut_ptr(),
			buffer.len() as u32,
			&mut error,
		)
	};
	(error == sys::EVRScreenshotError_VRScreenshotError_None && length > 1).then(|| {
		// SAFETY: OpenVR NUL-terminates what it wrote.
		let name = unsafe { CStr::from_ptr(buffer.as_ptr()) };
		PathBuf::from(name.to_string_lossy().into_owned())
	})
}

/// Whether the OpenVR runtime is SteamVR itself: xrizer ships no `vrserver`.
fn native_steamvr() -> bool {
	unsafe extern "C" {
		fn VR_GetRuntimePath(buffer: *mut c_char, size: u32, required: *mut u32) -> bool;
	}
	let mut buffer = [0 as c_char; 4096];
	let mut required = 0;
	// SAFETY: OpenVR writes at most `buffer.len()` bytes, NUL-terminated.
	if !unsafe { VR_GetRuntimePath(buffer.as_mut_ptr(), buffer.len() as u32, &mut required) } {
		return false;
	}
	// SAFETY: written and NUL-terminated above.
	let path = unsafe { CStr::from_ptr(buffer.as_ptr()) }
		.to_string_lossy()
		.into_owned();
	let server = if cfg!(windows) {
		"bin/win64/vrserver.exe"
	} else {
		"bin/linux64/vrserver"
	};
	Path::new(&path).join(server).is_file()
}

/// The SteamVR application key of `process`, such as VRChat's.
fn app_key(applications: &sys::VR_IVRApplications_FnTable, process: u32) -> Option<String> {
	let get = applications.GetApplicationKeyByProcessId?;
	if process == 0 {
		return None;
	}
	let mut buffer = [0 as c_char; sys::k_unMaxApplicationKeyLength as usize];
	// SAFETY: the buffer's length is passed with it.
	let error = unsafe { get(process, buffer.as_mut_ptr(), buffer.len() as u32) };
	// SAFETY: OpenVR NUL-terminates the key.
	(error == 0).then(|| {
		unsafe { CStr::from_ptr(buffer.as_ptr()) }
			.to_string_lossy()
			.into_owned()
	})
}

/// The function table of interface `version` (an `IVR…_Version` constant), from
/// this process's SteamVR connection, if it has one.
fn interface<T>(version: &[u8]) -> Result<&'static T, String> {
	let version = CStr::from_bytes_with_nul(version).map_err(|e| e.to_string())?;
	let name = CString::new(format!("FnTable:{}", version.to_string_lossy()))
		.map_err(|e| e.to_string())?;
	let mut error = 0;
	// SAFETY: OpenVR returns the table for `name`, valid while the connection is,
	// which the host keeps for its lifetime.
	let table = unsafe { sys::VR_GetGenericInterface(name.as_ptr(), &mut error) } as *const T;
	match unsafe { table.as_ref() } {
		Some(table) if error == 0 => Ok(table),
		_ => Err(format!("SteamVR isn't connected (OpenVR error {error}).")),
	}
}

#[test]
fn reports_no_connection_without_steamvr() {
	// No SteamVR connection in tests: it must say so, not crash or connect.
	let error = screenshot().unwrap_err();
	assert!(error.starts_with("SteamVR"), "{error}");
}
