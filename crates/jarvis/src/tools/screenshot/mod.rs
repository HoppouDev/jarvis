//! `screenshot`: what the user sees, from the VR layer, SteamVR or VRChat's window.

use std::time::Duration;

use rig_core::completion::ToolDefinition;
use rig_core::completion::message::{ToolName, ToolResultContent};

#[cfg(target_os = "linux")]
mod desktop;
#[cfg(windows)]
#[path = "desktop_windows.rs"]
mod desktop;
#[cfg(any(target_os = "linux", windows))]
mod steamvr;

pub(crate) const SCREENSHOT_TOOL: &str = "screenshot";

pub(super) fn screenshot_tool() -> ToolDefinition {
	ToolDefinition::new(
		ToolName::new(SCREENSHOT_TOOL).expect("non-empty tool name"),
		"See what the user sees in VRChat right now: their left eye's view in VR, or the \
		 game window in desktop mode. Use it when a question is about what they are \
		 looking at, such as what something is or what a sign says.",
		serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
	)
}

/// The longest side sent to the model: enough to read signs, and few image tokens.
const VIEW_SIZE: u32 = 1024;

/// What the user sees, with a caption for the model: the left eye while a VR app
/// draws through the capture layer, else SteamVR's view when it shows VRChat (on
/// the host's SteamVR connection), else VRChat's desktop window. Blocks.
fn screenshot() -> Result<(&'static str, image::RgbaImage), String> {
	if jarvis_vr_capture::vr_active() {
		let frame = jarvis_vr_capture::request(Duration::from_secs(3))?;
		let (width, height) = (frame.width, frame.height);
		let image = image::RgbaImage::from_raw(width, height, frame.into_rgba()?)
			.ok_or("The eye image is damaged.")?;
		return Ok(("The user's left eye in VR, now:", image));
	}
	// VRChat on SteamVR's OpenVR never loads the OpenXR layer; SteamVR's own
	// screenshot shows the view, through the host's SteamVR connection.
	#[cfg(any(target_os = "linux", windows))]
	let steamvr = match steamvr::screenshot() {
		Ok(image) => return Ok(("The user's view in VR through SteamVR, now:", image)),
		Err(why) => why,
	};
	// Every source's reason, so a VR user isn't told only that the window is missing.
	#[cfg(any(target_os = "linux", windows))]
	return desktop::capture()
		.map(|image| ("VRChat's window on the desktop, now:", image))
		.map_err(|desktop| {
			format!(
				"{desktop} In VR, Jarvis's capture layer hasn't drawn a frame (VRChat must be \
				 restarted after it is installed, and a sandbox must let it load), and \
				 SteamVR gave nothing: {steamvr}"
			)
		});
	#[cfg(not(any(target_os = "linux", windows)))]
	Err("Screenshots work only on Linux and Windows.".to_owned())
}

/// 32-bit little-endian pixels (blue, green, red, unused), as X11 and Windows
/// bitmaps give them, as opaque RGBA.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn bgrx_to_rgba(data: &[u8]) -> Vec<u8> {
	let (pixels, _) = data.as_chunks::<4>();
	pixels
		.iter()
		.flat_map(|[b, g, r, _]| [*r, *g, *b, 255])
		.collect()
}

#[test]
fn converts_desktop_pixels_to_opaque_rgba() {
	assert_eq!(
		bgrx_to_rgba(&[1, 2, 3, 0, 4, 5, 6, 9]),
		[3, 2, 1, 255, 6, 5, 4, 255]
	);
}

/// The screenshot as a JPEG for the model, with its caption, or why there is none.
fn screenshot_jpeg() -> Result<(&'static str, Vec<u8>), String> {
	let (caption, image) = screenshot()?;
	let small = image::DynamicImage::ImageRgba8(image)
		.thumbnail(VIEW_SIZE, VIEW_SIZE)
		.to_rgb8();
	let mut jpeg = Vec::new();
	image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
		.encode_image(&small)
		.map_err(|e| e.to_string())?;
	Ok((caption, jpeg))
}

/// The screenshot tool's result: the image, or the reason as text, with the JPEG
/// for the host's activity.
pub(crate) async fn screenshot_result() -> (Vec<ToolResultContent>, Option<Vec<u8>>) {
	use base64::Engine as _;
	use rig_core::completion::message::{DocumentSourceKind, Image, ImageMediaType};
	match tokio::task::spawn_blocking(screenshot_jpeg).await {
		Ok(Ok((caption, jpeg))) => (
			vec![
				ToolResultContent::text(caption),
				ToolResultContent::Image(Image {
					data: DocumentSourceKind::base64(
						base64::engine::general_purpose::STANDARD.encode(&jpeg),
					),
					media_type: Some(ImageMediaType::JPEG),
					detail: None,
					native: None,
				}),
			],
			Some(jpeg),
		),
		Ok(Err(why)) => (
			vec![ToolResultContent::text(format!("Could not see: {why}"))],
			None,
		),
		Err(_) => (
			vec![ToolResultContent::text(
				"Could not see: the capture stopped.",
			)],
			None,
		),
	}
}
