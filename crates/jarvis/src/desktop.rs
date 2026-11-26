//! Desktop-mode screenshots: VRChat's window, read over the X protocol. Proton runs
//! VRChat as an X11 client, under XWayland on a Wayland desktop.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, MapState};
use x11rb::rust_connection::RustConnection;

/// Steam names a Proton game's windows after its app id: VRChat's is 438100.
const CLASS: &[u8] = b"steam_app_438100";

/// VRChat's largest visible window, as RGBA. Blocks.
pub fn capture() -> Result<image::RgbaImage, String> {
	let failed = |e: &dyn std::fmt::Display| format!("Could not read VRChat's window: {e}");
	let (conn, screen) = RustConnection::connect(None)
		.map_err(|_| "No X display, so VRChat's window can't be read.")?;
	let setup = conn.setup();
	let root = setup.roots[screen].root;
	let clients = conn
		.intern_atom(false, b"_NET_CLIENT_LIST")
		.map_err(|e| failed(&e))?
		.reply()
		.map_err(|e| failed(&e))?
		.atom;
	let windows = conn
		.get_property(false, root, clients, AtomEnum::WINDOW, 0, u32::MAX)
		.map_err(|e| failed(&e))?
		.reply()
		.map_err(|e| failed(&e))?;
	// All requests first, then the replies: one wait for every window, not three each.
	let pending: Vec<_> = windows
		.value32()
		.into_iter()
		.flatten()
		.map(|window| {
			(
				window,
				conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
					.ok(),
				conn.get_window_attributes(window).ok(),
				conn.get_geometry(window).ok(),
			)
		})
		.collect();
	let mut best = None;
	for (window, class, attributes, geometry) in pending {
		let class = class.and_then(|cookie| cookie.reply().ok());
		let attributes = attributes.and_then(|cookie| cookie.reply().ok());
		let geometry = geometry.and_then(|cookie| cookie.reply().ok());
		// "instance\0class\0"
		let is_vrchat = class.is_some_and(|c| c.value.split(|&b| b == 0).any(|part| part == CLASS));
		let visible = attributes.filter(|a| a.map_state == MapState::VIEWABLE);
		if let (true, Some(attributes), Some(geometry)) = (is_vrchat, visible, geometry) {
			let area = u32::from(geometry.width) * u32::from(geometry.height);
			if best.as_ref().is_none_or(|(_, _, _, most)| area > *most) {
				best = Some((window, attributes.visual, geometry, area));
			}
		}
	}
	let (window, visual, geometry, _) =
		best.ok_or("VRChat's window isn't open (or is minimized).")?;
	// Only the part on screen: X refuses to read a window beyond the screen's edges.
	let origin = conn
		.translate_coordinates(window, root, 0, 0)
		.map_err(|e| failed(&e))?
		.reply()
		.map_err(|e| failed(&e))?;
	let screen = &setup.roots[screen];
	let (dx, dy) = (i32::from(origin.dst_x), i32::from(origin.dst_y));
	let (left, top) = ((-dx).max(0), (-dy).max(0));
	let right = i32::from(geometry.width).min(i32::from(screen.width_in_pixels) - dx);
	let bottom = i32::from(geometry.height).min(i32::from(screen.height_in_pixels) - dy);
	if right <= left || bottom <= top {
		return Err("VRChat's window is off the screen.".to_owned());
	}
	let (width, height) = ((right - left) as u16, (bottom - top) as u16);
	let image = conn
		.get_image(
			ImageFormat::Z_PIXMAP,
			window,
			left as i16,
			top as i16,
			width,
			height,
			u32::MAX,
		)
		.map_err(|e| failed(&e))?
		.reply()
		.map_err(|e| failed(&e))?;
	let masks = setup
		.roots
		.iter()
		.flat_map(|root| &root.allowed_depths)
		.flat_map(|depth| &depth.visuals)
		.find(|v| v.visual_id == visual)
		.map(|v| (v.red_mask, v.green_mask, v.blue_mask));
	let bits = setup
		.pixmap_formats
		.iter()
		.find(|format| format.depth == image.depth)
		.map(|format| format.bits_per_pixel);
	// Every desktop X server today: 32-bit pixels, blue in the lowest byte, little-endian.
	if masks != Some((0xff_0000, 0xff00, 0xff))
		|| bits != Some(32)
		|| setup.image_byte_order != ImageOrder::LSB_FIRST
	{
		return Err("VRChat's window uses a pixel layout that isn't supported.".to_owned());
	}
	image::RgbaImage::from_raw(
		u32::from(width),
		u32::from(height),
		bgrx_to_rgba(&image.data),
	)
	.ok_or_else(|| "VRChat's window image was cut short.".to_owned())
}

/// X's little-endian 32-bit pixels (blue, green, red, unused) as opaque RGBA.
fn bgrx_to_rgba(data: &[u8]) -> Vec<u8> {
	let (pixels, _) = data.as_chunks::<4>();
	pixels
		.iter()
		.flat_map(|[b, g, r, _]| [*r, *g, *b, 255])
		.collect()
}

#[test]
fn converts_x_pixels_to_opaque_rgba() {
	assert_eq!(
		bgrx_to_rgba(&[1, 2, 3, 0, 4, 5, 6, 9]),
		[3, 2, 1, 255, 6, 5, 4, 255]
	);
}
