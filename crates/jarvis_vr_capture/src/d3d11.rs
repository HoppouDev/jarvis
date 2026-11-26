//! Copying an eye out of a D3D11 swapchain image, for VR apps on Windows (VRChat
//! renders with D3D11 there).

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D11::{
	D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
	D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface as _;

/// The app's device, with a reference of our own: the session's binding only lends
/// it. Kept as an address, as the layer's state must be `Send`.
pub struct Device(usize);

impl Device {
	/// # Safety
	/// `raw` is the `ID3D11Device` from a session's graphics binding, or null.
	pub unsafe fn borrow(raw: *mut c_void) -> Option<Self> {
		let device = unsafe { ID3D11Device::from_raw_borrowed(&raw) }?;
		Some(Self(device.clone().into_raw() as usize))
	}

	/// A counted reference for one use.
	fn get(&self) -> Option<ID3D11Device> {
		let raw = self.0 as *mut c_void;
		// SAFETY: our own reference keeps it alive until `drop`.
		unsafe { ID3D11Device::from_raw_borrowed(&raw) }.cloned()
	}
}

impl Drop for Device {
	fn drop(&mut self) {
		// Gives back the reference `borrow` took.
		drop(unsafe { ID3D11Device::from_raw(self.0 as *mut c_void) });
	}
}

/// Copies `width`×`height` pixels at (`x`, `y`) of array slice `layer` of `texture`
/// (a swapchain image, `ID3D11Texture2D`) through a staging texture, as tightly
/// packed 32-bit pixels. Runs on the thread that called `xrEndFrame`, which for
/// D3D11 apps is the one that renders, so the immediate context is ours to use.
///
/// # Safety
/// `texture` is a live swapchain image of `device`.
pub unsafe fn copy(
	device: &Device,
	texture: u64,
	(x, y, width, height, layer): (u32, u32, u32, u32, u32),
) -> Result<Vec<u8>, String> {
	let error = |e: windows::core::Error| format!("D3D11 error {e}");
	let device = device.get().ok_or("The D3D11 device is gone.")?;
	let raw = texture as usize as *mut c_void;
	let source =
		unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }.ok_or("The eye image is gone.")?;
	let mut desc = D3D11_TEXTURE2D_DESC::default();
	unsafe { source.GetDesc(&mut desc) };
	if desc.SampleDesc.Count > 1 {
		return Err("This app's eye images are multisampled and can't be copied.".to_owned());
	}
	let staging_desc = D3D11_TEXTURE2D_DESC {
		Width: width,
		Height: height,
		MipLevels: 1,
		ArraySize: 1,
		Format: desc.Format,
		SampleDesc: DXGI_SAMPLE_DESC {
			Count: 1,
			Quality: 0,
		},
		Usage: D3D11_USAGE_STAGING,
		BindFlags: 0,
		CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
		MiscFlags: 0,
	};
	let mut staging = None;
	unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }.map_err(error)?;
	let staging = staging.ok_or("Could not make a staging texture.")?;
	let context = unsafe { device.GetImmediateContext() }.map_err(error)?;
	let region = D3D11_BOX {
		left: x,
		top: y,
		front: 0,
		right: x + width,
		bottom: y + height,
		back: 1,
	};
	// D3D11CalcSubresource for mip 0 of slice `layer`.
	let subresource = layer * desc.MipLevels.max(1);
	unsafe {
		context.CopySubresourceRegion(&staging, 0, 0, 0, 0, source, subresource, Some(&region));
	}
	let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
	// Waits for the copy: Map blocks until the GPU has written the staging texture.
	unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.map_err(error)?;
	let row = width as usize * 4;
	let mut pixels = Vec::with_capacity(row * height as usize);
	for line in 0..height as usize {
		let start = unsafe { (mapped.pData as *const u8).add(line * mapped.RowPitch as usize) };
		pixels.extend_from_slice(unsafe { std::slice::from_raw_parts(start, row) });
	}
	unsafe { context.Unmap(&staging, 0) };
	Ok(pixels)
}
