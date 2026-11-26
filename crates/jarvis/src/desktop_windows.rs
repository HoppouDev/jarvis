//! Desktop-mode screenshots on Windows: VRChat's window, drawn into a bitmap by
//! `PrintWindow`. Used in VR too when VRChat runs through SteamVR's OpenVR, which
//! never loads the OpenXR capture layer: then it is VRChat's mirror of the view.

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
	BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
	DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SelectObject,
};
use windows_sys::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetClientRect, IsIconic};

/// Draws DirectX content too (Windows 8.1 and later), which a plain copy of the
/// window leaves black; windows-sys doesn't name it.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = 2;

/// VRChat's window, as RGBA. Blocks.
pub fn capture() -> Result<image::RgbaImage, String> {
	// Unity titles the window with the product name.
	let title: Vec<u16> = "VRChat\0".encode_utf16().collect();
	let window = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
	if window.is_null() {
		return Err("VRChat's window isn't open.".to_owned());
	}
	if unsafe { IsIconic(window) } != 0 {
		return Err("VRChat's window is minimized.".to_owned());
	}
	let mut client = RECT {
		left: 0,
		top: 0,
		right: 0,
		bottom: 0,
	};
	if unsafe { GetClientRect(window, &mut client) } == 0 {
		return Err("Could not read VRChat's window size.".to_owned());
	}
	let (width, height) = (client.right - client.left, client.bottom - client.top);
	if width <= 0 || height <= 0 {
		return Err("VRChat's window is empty.".to_owned());
	}
	let bgra = unsafe { print(window, width, height) }?;
	image::RgbaImage::from_raw(width as u32, height as u32, crate::bgrx_to_rgba(&bgra))
		.ok_or_else(|| "VRChat's window image was cut short.".to_owned())
}

/// The window's client area as top-down 32-bit BGRX rows. Every GDI object made
/// here is released whatever happens.
unsafe fn print(window: HWND, width: i32, height: i32) -> Result<Vec<u8>, String> {
	unsafe {
		let screen = GetDC(std::ptr::null_mut());
		let dc = CreateCompatibleDC(screen);
		let bitmap = CreateCompatibleBitmap(screen, width, height);
		let previous = SelectObject(dc, bitmap);
		let printed = PrintWindow(window, dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0;
		// Deselected first: GetDIBits wants the bitmap out of any device context.
		SelectObject(dc, previous);
		let mut info = BITMAPINFO {
			bmiHeader: BITMAPINFOHEADER {
				biSize: size_of::<BITMAPINFOHEADER>() as u32,
				biWidth: width,
				// Negative: rows top to bottom, as images store them.
				biHeight: -height,
				biPlanes: 1,
				biBitCount: 32,
				biCompression: BI_RGB,
				..std::mem::zeroed()
			},
			..std::mem::zeroed()
		};
		let mut pixels = vec![0u8; width as usize * height as usize * 4];
		let rows = if printed {
			GetDIBits(
				dc,
				bitmap,
				0,
				height as u32,
				pixels.as_mut_ptr().cast(),
				&mut info,
				DIB_RGB_COLORS,
			)
		} else {
			0
		};
		DeleteObject(bitmap);
		DeleteDC(dc);
		ReleaseDC(std::ptr::null_mut(), screen);
		match (printed, rows) {
			(false, _) => Err("Windows couldn't draw VRChat's window.".to_owned()),
			(true, 0) => Err("Could not read VRChat's window image.".to_owned()),
			_ => Ok(pixels),
		}
	}
}
