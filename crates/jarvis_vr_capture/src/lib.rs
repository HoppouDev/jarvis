//! An implicit OpenXR API layer that copies the left eye of a VR app's last
//! submitted frame when the host app asks, so Jarvis can look at what the user sees.
//!
//! The loader puts it in every OpenXR app. It only forwards calls until a capture
//! is requested (a file appears in [`capture_dir`]); then, inside `xrEndFrame`, it
//! copies view 0 of the first projection layer to host memory and writes
//! [`FRAME`]. Overlay sessions (WayVR) and non-Vulkan sessions are left alone.
//! Every hook catches panics and falls back to the next layer: a bug here must
//! never take VRChat down.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use ash::vk;
use ash::vk::Handle as _;
use openxr_sys as xr;
use openxr_sys::Handle as _;
use openxr_sys::pfn;

/// The layer's name, as in its manifest.
pub const LAYER_NAME: &str = "XR_APILAYER_JARVIS_vr_capture";
/// Asks the layer for one capture.
pub const REQUEST: &str = "request";
/// The captured eye: [`MAGIC`], width, height and `VkFormat` as little-endian u32,
/// then tightly packed pixels.
pub const FRAME: &str = "eye.raw";
/// Why a requested capture failed, as text.
pub const ERROR: &str = "eye.err";
pub const MAGIC: &[u8; 4] = b"PXR1";
/// Touched about once a second while a VR app with the layer submits frames.
pub const ALIVE: &str = "vr.alive";

/// Where the host app and the layer meet; the home folder is shared with Steam's
/// container. Named for poibox, the first host, so installed layers keep working.
pub fn capture_dir() -> Option<PathBuf> {
	let home = std::env::var_os("HOME")?;
	Some(PathBuf::from(home).join(".cache/poibox/vr-capture"))
}

/// A captured eye as [`FRAME`] stores it.
pub struct Frame {
	pub width: u32,
	pub height: u32,
	pub format: i32,
	pub pixels: Vec<u8>,
}

impl Frame {
	pub fn encode(&self) -> Vec<u8> {
		let mut bytes = Vec::with_capacity(16 + self.pixels.len());
		bytes.extend_from_slice(MAGIC);
		for value in [self.width, self.height, self.format as u32] {
			bytes.extend_from_slice(&value.to_le_bytes());
		}
		bytes.extend_from_slice(&self.pixels);
		bytes
	}

	/// The pixels as RGBA, for the 8-bit formats VR apps submit eyes in.
	pub fn into_rgba(self) -> Result<Vec<u8>, String> {
		let format = vk::Format::from_raw(self.format);
		let mut pixels = self.pixels;
		match format {
			vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => {}
			vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => {
				for pixel in pixels.as_chunks_mut::<4>().0 {
					pixel.swap(0, 2);
				}
			}
			other => {
				return Err(format!(
					"The VR app's eye format (Vulkan {}) isn't supported yet.",
					other.as_raw()
				));
			}
		}
		Ok(pixels)
	}

	pub fn decode(mut bytes: Vec<u8>) -> Option<Self> {
		if bytes.get(..4)? != MAGIC {
			return None;
		}
		let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
		let (width, height, format) = (word(4)?, word(8)?, word(12)? as i32);
		let pixels = bytes.split_off(16);
		(pixels.len() == width as usize * height as usize * 4).then_some(Self {
			width,
			height,
			format,
			pixels,
		})
	}
}

#[test]
fn frames_round_trip() {
	let frame = Frame {
		width: 2,
		height: 1,
		format: vk::Format::R8G8B8A8_SRGB.as_raw(),
		pixels: vec![1, 2, 3, 4, 5, 6, 7, 8],
	};
	let decoded = Frame::decode(frame.encode()).unwrap();
	assert_eq!((decoded.width, decoded.height), (2, 1));
	assert_eq!(decoded.format, frame.format);
	assert_eq!(decoded.pixels, frame.pixels);
	let bgra = Frame {
		format: vk::Format::B8G8R8A8_SRGB.as_raw(),
		..Frame::decode(frame.encode()).unwrap()
	};
	assert_eq!(bgra.into_rgba().unwrap(), [3, 2, 1, 4, 7, 6, 5, 8]);
	let float = Frame {
		format: vk::Format::R16G16B16A16_SFLOAT.as_raw(),
		..Frame::decode(frame.encode()).unwrap()
	};
	assert!(float.into_rgba().is_err());
	let mut short = frame.encode();
	short.pop();
	assert!(Frame::decode(short).is_none());
}

/// The runtime's (or next layer's) functions.
struct Next {
	get_instance_proc_addr: pfn::GetInstanceProcAddr,
	create_session: pfn::CreateSession,
	destroy_session: pfn::DestroySession,
	create_swapchain: pfn::CreateSwapchain,
	destroy_swapchain: pfn::DestroySwapchain,
	enumerate_swapchain_images: pfn::EnumerateSwapchainImages,
	acquire_swapchain_image: pfn::AcquireSwapchainImage,
	release_swapchain_image: pfn::ReleaseSwapchainImage,
	end_frame: pfn::EndFrame,
}

static NEXT: OnceLock<Next> = OnceLock::new();
static STATE: Mutex<Option<State>> = Mutex::new(None);
static VULKAN: OnceLock<Option<ash::Entry>> = OnceLock::new();

#[derive(Default)]
struct State {
	sessions: HashMap<u64, Gpu>,
	swapchains: HashMap<u64, Chain>,
}

/// The app's Vulkan device, from its session's graphics binding.
struct Gpu {
	device: ash::Device,
	queue: vk::Queue,
	queue_family: u32,
	memory: vk::PhysicalDeviceMemoryProperties,
}

struct Chain {
	session: u64,
	format: i64,
	width: u32,
	height: u32,
	/// Created with transfer-source usage, so it can be copied.
	copyable: bool,
	images: Vec<vk::Image>,
	acquired: VecDeque<u32>,
	released: Option<u32>,
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
	let mut state = STATE
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner());
	f(state.get_or_insert_with(State::default))
}

/// Runs a hook body, turning a panic into `fallback` instead of unwinding into the app.
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
	catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// # Safety
/// Called by the OpenXR loader with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn xrNegotiateLoaderApiLayerInterface(
	loader_info: *const xr::NegotiateLoaderInfo,
	_layer_name: *const c_char,
	request: *mut xr::NegotiateApiLayerRequest,
) -> xr::Result {
	let (Some(info), Some(request)) =
		(unsafe { loader_info.as_ref() }, unsafe { request.as_mut() })
	else {
		return xr::Result::ERROR_INITIALIZATION_FAILED;
	};
	if info.struct_type != xr::LoaderInterfaceStructs::LOADER_INFO
		|| info.min_interface_version > 1
		|| info.max_interface_version < 1
	{
		return xr::Result::ERROR_INITIALIZATION_FAILED;
	}
	request.layer_interface_version = 1;
	request.layer_api_version = xr::CURRENT_API_VERSION;
	request.get_instance_proc_addr = Some(get_instance_proc_addr);
	request.create_api_layer_instance = Some(create_api_layer_instance);
	xr::Result::SUCCESS
}

unsafe extern "system" fn create_api_layer_instance(
	info: *const xr::InstanceCreateInfo,
	layer_info: *const xr::ApiLayerCreateInfo,
	instance: *mut xr::Instance,
) -> xr::Result {
	let Some(layer) = (unsafe { layer_info.as_ref() }) else {
		return xr::Result::ERROR_INITIALIZATION_FAILED;
	};
	let Some(next_info) = (unsafe { layer.next_info.as_ref() }) else {
		return xr::Result::ERROR_INITIALIZATION_FAILED;
	};
	let (Some(next_gipa), Some(next_create)) = (
		next_info.next_get_instance_proc_addr,
		next_info.next_create_api_layer_instance,
	) else {
		return xr::Result::ERROR_INITIALIZATION_FAILED;
	};
	// The next layer sees the chain without this one.
	let mut forwarded = *layer;
	forwarded.next_info = next_info.next;
	let result = unsafe { next_create(info, &forwarded, instance) };
	if result != xr::Result::SUCCESS {
		return result;
	}
	let instance = unsafe { *instance };
	// One runtime per process, so its functions are the same for every instance.
	if let Some(next) = unsafe { load_next(instance, next_gipa) } {
		let _ = NEXT.set(next);
	}
	result
}

unsafe fn load_next(instance: xr::Instance, gipa: pfn::GetInstanceProcAddr) -> Option<Next> {
	unsafe fn get<T: Copy>(
		instance: xr::Instance,
		gipa: pfn::GetInstanceProcAddr,
		name: &CStr,
	) -> Option<T> {
		let mut function = None;
		let result = unsafe { gipa(instance, name.as_ptr(), &mut function) };
		let function = function.filter(|_| result == xr::Result::SUCCESS)?;
		// SAFETY: the runtime returned the function named `name`, whose type is T.
		Some(unsafe { std::mem::transmute_copy::<pfn::VoidFunction, T>(&function) })
	}
	unsafe {
		Some(Next {
			get_instance_proc_addr: gipa,
			create_session: get(instance, gipa, c"xrCreateSession")?,
			destroy_session: get(instance, gipa, c"xrDestroySession")?,
			create_swapchain: get(instance, gipa, c"xrCreateSwapchain")?,
			destroy_swapchain: get(instance, gipa, c"xrDestroySwapchain")?,
			enumerate_swapchain_images: get(instance, gipa, c"xrEnumerateSwapchainImages")?,
			acquire_swapchain_image: get(instance, gipa, c"xrAcquireSwapchainImage")?,
			release_swapchain_image: get(instance, gipa, c"xrReleaseSwapchainImage")?,
			end_frame: get(instance, gipa, c"xrEndFrame")?,
		})
	}
}

unsafe extern "system" fn get_instance_proc_addr(
	instance: xr::Instance,
	name: *const c_char,
	function: *mut Option<pfn::VoidFunction>,
) -> xr::Result {
	let Some(next) = NEXT.get() else {
		return xr::Result::ERROR_HANDLE_INVALID;
	};
	let result = unsafe { (next.get_instance_proc_addr)(instance, name, function) };
	if result != xr::Result::SUCCESS || name.is_null() || function.is_null() {
		return result;
	}
	macro_rules! hook {
		($f:expr, $t:ty) => {{
			let f: $t = $f;
			// SAFETY: the loader casts it back to the type for this name.
			Some(unsafe { std::mem::transmute::<$t, pfn::VoidFunction>(f) })
		}};
	}
	let ours = match unsafe { CStr::from_ptr(name) }.to_bytes() {
		b"xrGetInstanceProcAddr" => hook!(get_instance_proc_addr, pfn::GetInstanceProcAddr),
		b"xrCreateSession" => hook!(create_session, pfn::CreateSession),
		b"xrDestroySession" => hook!(destroy_session, pfn::DestroySession),
		b"xrCreateSwapchain" => hook!(create_swapchain, pfn::CreateSwapchain),
		b"xrDestroySwapchain" => hook!(destroy_swapchain, pfn::DestroySwapchain),
		b"xrEnumerateSwapchainImages" => {
			hook!(enumerate_swapchain_images, pfn::EnumerateSwapchainImages)
		}
		b"xrAcquireSwapchainImage" => hook!(acquire_swapchain_image, pfn::AcquireSwapchainImage),
		b"xrReleaseSwapchainImage" => hook!(release_swapchain_image, pfn::ReleaseSwapchainImage),
		b"xrEndFrame" => hook!(end_frame, pfn::EndFrame),
		_ => None,
	};
	if ours.is_some() {
		unsafe { *function = ours };
	}
	result
}

fn next() -> &'static Next {
	NEXT.get()
		.expect("hooks are only handed out after the instance exists")
}

/// The structures chained from `next` (`ty`, then `next`), as raw headers.
unsafe fn chain(
	mut next: *const std::ffi::c_void,
) -> impl Iterator<Item = *const xr::BaseInStructure> {
	std::iter::from_fn(move || {
		let header = next as *const xr::BaseInStructure;
		let current = unsafe { header.as_ref() }?;
		next = current.next as *const _;
		Some(header)
	})
}

unsafe extern "system" fn create_session(
	instance: xr::Instance,
	info: *const xr::SessionCreateInfo,
	session: *mut xr::Session,
) -> xr::Result {
	let result = unsafe { (next().create_session)(instance, info, session) };
	if result == xr::Result::SUCCESS {
		guard((), || unsafe { track_session(info, *session) });
	}
	result
}

unsafe fn track_session(info: *const xr::SessionCreateInfo, session: xr::Session) {
	let Some(info) = (unsafe { info.as_ref() }) else {
		return;
	};
	let mut binding = None;
	for header in unsafe { chain(info.next) } {
		match unsafe { (*header).ty } {
			// An overlay (WayVR) is not what the user looks at; leave it alone.
			xr::StructureType::SESSION_CREATE_INFO_OVERLAY_EXTX => return,
			xr::StructureType::GRAPHICS_BINDING_VULKAN_KHR => {
				binding = Some(unsafe { *(header as *const xr::GraphicsBindingVulkanKHR) });
			}
			_ => {}
		}
	}
	let Some(binding) = binding else { return };
	let Some(entry) = VULKAN.get_or_init(|| unsafe { ash::Entry::load() }.ok()) else {
		return;
	};
	let instance = unsafe {
		ash::Instance::load(
			entry.static_fn(),
			vk::Instance::from_raw(binding.instance as u64),
		)
	};
	let physical = vk::PhysicalDevice::from_raw(binding.physical_device as u64);
	let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
	let device = unsafe {
		ash::Device::load(
			instance.fp_v1_0(),
			vk::Device::from_raw(binding.device as u64),
		)
	};
	let queue = unsafe { device.get_device_queue(binding.queue_family_index, binding.queue_index) };
	with_state(|state| {
		state.sessions.insert(
			session.into_raw(),
			Gpu {
				device,
				queue,
				queue_family: binding.queue_family_index,
				memory,
			},
		);
	});
}

unsafe extern "system" fn destroy_session(session: xr::Session) -> xr::Result {
	guard((), || {
		with_state(|state| {
			state.sessions.remove(&session.into_raw());
			state
				.swapchains
				.retain(|_, chain| chain.session != session.into_raw());
		})
	});
	unsafe { (next().destroy_session)(session) }
}

unsafe extern "system" fn create_swapchain(
	session: xr::Session,
	info: *const xr::SwapchainCreateInfo,
	swapchain: *mut xr::Swapchain,
) -> xr::Result {
	let tracked = guard(false, || {
		with_state(|state| state.sessions.contains_key(&session.into_raw()))
	});
	let Some(original) = (unsafe { info.as_ref() }).filter(|_| tracked) else {
		return unsafe { (next().create_swapchain)(session, info, swapchain) };
	};
	let color = original
		.usage_flags
		.contains(xr::SwapchainUsageFlags::COLOR_ATTACHMENT);
	let mut copyable = original
		.usage_flags
		.contains(xr::SwapchainUsageFlags::TRANSFER_SRC);
	let mut result = xr::Result::ERROR_RUNTIME_FAILURE;
	if color && !copyable && original.sample_count <= 1 && original.face_count == 1 {
		// Copying out needs transfer-source usage, which the app didn't ask for.
		let mut widened = *original;
		widened.usage_flags |= xr::SwapchainUsageFlags::TRANSFER_SRC;
		result = unsafe { (next().create_swapchain)(session, &widened, swapchain) };
		copyable = result == xr::Result::SUCCESS;
	}
	if result != xr::Result::SUCCESS {
		result = unsafe { (next().create_swapchain)(session, info, swapchain) };
	}
	if result == xr::Result::SUCCESS {
		guard((), || {
			with_state(|state| {
				state.swapchains.insert(
					unsafe { *swapchain }.into_raw(),
					Chain {
						session: session.into_raw(),
						format: original.format,
						width: original.width,
						height: original.height,
						copyable: copyable && color,
						images: Vec::new(),
						acquired: VecDeque::new(),
						released: None,
					},
				);
			})
		});
	}
	result
}

unsafe extern "system" fn destroy_swapchain(swapchain: xr::Swapchain) -> xr::Result {
	guard((), || {
		with_state(|state| state.swapchains.remove(&swapchain.into_raw()));
	});
	unsafe { (next().destroy_swapchain)(swapchain) }
}

unsafe extern "system" fn enumerate_swapchain_images(
	swapchain: xr::Swapchain,
	capacity: u32,
	count: *mut u32,
	images: *mut xr::SwapchainImageBaseHeader,
) -> xr::Result {
	let result = unsafe { (next().enumerate_swapchain_images)(swapchain, capacity, count, images) };
	if result == xr::Result::SUCCESS && capacity > 0 && !images.is_null() && !count.is_null() {
		guard((), || {
			if unsafe { (*images).ty } != xr::StructureType::SWAPCHAIN_IMAGE_VULKAN_KHR {
				return;
			}
			let listed = unsafe {
				std::slice::from_raw_parts(
					images as *const xr::SwapchainImageVulkanKHR,
					*count as usize,
				)
			};
			with_state(|state| {
				if let Some(chain) = state.swapchains.get_mut(&swapchain.into_raw()) {
					chain.images = listed
						.iter()
						.map(|image| vk::Image::from_raw(image.image))
						.collect();
				}
			});
		});
	}
	result
}

unsafe extern "system" fn acquire_swapchain_image(
	swapchain: xr::Swapchain,
	info: *const xr::SwapchainImageAcquireInfo,
	index: *mut u32,
) -> xr::Result {
	let result = unsafe { (next().acquire_swapchain_image)(swapchain, info, index) };
	if result == xr::Result::SUCCESS && !index.is_null() {
		let index = unsafe { *index };
		guard((), || {
			with_state(|state| {
				if let Some(chain) = state.swapchains.get_mut(&swapchain.into_raw()) {
					chain.acquired.push_back(index);
				}
			})
		});
	}
	result
}

unsafe extern "system" fn release_swapchain_image(
	swapchain: xr::Swapchain,
	info: *const xr::SwapchainImageReleaseInfo,
) -> xr::Result {
	let result = unsafe { (next().release_swapchain_image)(swapchain, info) };
	if result == xr::Result::SUCCESS {
		guard((), || {
			with_state(|state| {
				if let Some(chain) = state.swapchains.get_mut(&swapchain.into_raw()) {
					// Images are released in the order they were acquired.
					chain.released = chain.acquired.pop_front().or(chain.released);
				}
			})
		});
	}
	result
}

unsafe extern "system" fn end_frame(
	session: xr::Session,
	info: *const xr::FrameEndInfo,
) -> xr::Result {
	guard((), || {
		mark_alive(session);
		unsafe { capture_if_requested(session, info) }
	});
	unsafe { (next().end_frame)(session, info) }
}

/// Touches [`ALIVE`] at most once a second for a tracked session, so the host can
/// tell VR from desktop mode without waiting for a request to time out.
fn mark_alive(session: xr::Session) {
	static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
	let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
	if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1))
		|| !with_state(|state| state.sessions.contains_key(&session.into_raw()))
	{
		return;
	}
	*last = Some(std::time::Instant::now());
	let Some(dir) = capture_dir() else { return };
	let _ = std::fs::create_dir_all(&dir);
	if let Ok(file) = std::fs::File::options()
		.create(true)
		.truncate(false)
		.write(true)
		.open(dir.join(ALIVE))
	{
		let _ = file.set_modified(std::time::SystemTime::now());
	}
}

unsafe fn capture_if_requested(session: xr::Session, info: *const xr::FrameEndInfo) {
	let Some(dir) = capture_dir() else { return };
	let request = dir.join(REQUEST);
	// One stat per frame; the request file is removed before capturing.
	if !request.exists() {
		return;
	}
	let Some(info) = (unsafe { info.as_ref() }) else {
		return;
	};
	if !with_state(|state| state.sessions.contains_key(&session.into_raw())) {
		return;
	}
	let _ = std::fs::remove_file(&request);
	let outcome = unsafe { capture(session, info) };
	// Written off the render thread: a full eye is tens of megabytes.
	std::thread::spawn(move || {
		let (name, bytes) = match outcome {
			Ok(frame) => (FRAME, frame.encode()),
			Err(why) => (ERROR, why.into_bytes()),
		};
		let partial = dir.join(format!("{name}.part"));
		if std::fs::write(&partial, bytes).is_ok() {
			let _ = std::fs::rename(&partial, dir.join(name));
		}
	});
}

/// Copies view 0 of the first projection layer. Runs inside `xrEndFrame`, where the
/// app lets the runtime use its queue (Proton holds DXVK's queue lock there).
unsafe fn capture(session: xr::Session, info: &xr::FrameEndInfo) -> Result<Frame, String> {
	let layers = if info.layers.is_null() {
		&[][..]
	} else {
		unsafe { std::slice::from_raw_parts(info.layers, info.layer_count as usize) }
	};
	let projection = layers
		.iter()
		.filter_map(|layer| unsafe { layer.as_ref() })
		.find(|layer| layer.ty == xr::StructureType::COMPOSITION_LAYER_PROJECTION)
		.map(|layer| unsafe { &*(layer as *const _ as *const xr::CompositionLayerProjection) })
		.ok_or("The VR app submitted no 3D view this frame.")?;
	let view = match projection.view_count {
		0 => None,
		_ => unsafe { projection.views.as_ref() },
	}
	.ok_or("The VR app submitted no eye view.")?;
	let sub = view.sub_image;
	with_state(|state| {
		let gpu = state
			.sessions
			.get(&session.into_raw())
			.ok_or("Unknown session.")?;
		let chain = state
			.swapchains
			.get(&sub.swapchain.into_raw())
			.ok_or("Unknown swapchain.")?;
		if !chain.copyable {
			return Err("This app's eye images can't be copied.".to_owned());
		}
		let image = chain
			.released
			.and_then(|index| chain.images.get(index as usize).copied())
			.ok_or("No eye image was released yet.")?;
		let x = sub.image_rect.offset.x.clamp(0, chain.width as i32);
		let y = sub.image_rect.offset.y.clamp(0, chain.height as i32);
		let width = (sub.image_rect.extent.width.max(0) as u32).min(chain.width - x as u32);
		let height = (sub.image_rect.extent.height.max(0) as u32).min(chain.height - y as u32);
		if width == 0 || height == 0 {
			return Err("The eye view is empty.".to_owned());
		}
		let format = vk::Format::from_raw(chain.format as i32);
		let region = (
			vk::Offset2D { x, y },
			vk::Extent2D { width, height },
			sub.image_array_index,
		);
		let pixels = unsafe { copy_to_host(gpu, image, region) }
			.map_err(|e| format!("Vulkan error {e:?}"))?;
		Ok(Frame {
			width,
			height,
			format: format.as_raw(),
			pixels,
		})
	})
}

/// The temporary Vulkan objects of one copy, freed together.
#[derive(Default)]
struct Scratch {
	buffer: vk::Buffer,
	memory: vk::DeviceMemory,
	pool: vk::CommandPool,
	fence: vk::Fence,
}

impl Scratch {
	/// Null handles are ignored by Vulkan's destroy and free calls.
	unsafe fn free(self, device: &ash::Device) {
		unsafe {
			device.destroy_fence(self.fence, None);
			device.destroy_command_pool(self.pool, None);
			device.destroy_buffer(self.buffer, None);
			device.free_memory(self.memory, None);
		}
	}
}

unsafe fn copy_to_host(
	gpu: &Gpu,
	image: vk::Image,
	region: (vk::Offset2D, vk::Extent2D, u32),
) -> Result<Vec<u8>, vk::Result> {
	let mut scratch = Scratch::default();
	let result = unsafe { record_and_read(gpu, image, region, &mut scratch) };
	// A copy still running after the timeout may use them; leaking is safer than freeing.
	if result != Err(vk::Result::TIMEOUT) {
		unsafe { scratch.free(&gpu.device) };
	}
	result
}

unsafe fn record_and_read(
	gpu: &Gpu,
	image: vk::Image,
	(offset, extent, layer): (vk::Offset2D, vk::Extent2D, u32),
	scratch: &mut Scratch,
) -> Result<Vec<u8>, vk::Result> {
	let device = &gpu.device;
	let size = u64::from(extent.width) * u64::from(extent.height) * 4;
	unsafe {
		scratch.buffer = device.create_buffer(
			&vk::BufferCreateInfo::default()
				.size(size)
				.usage(vk::BufferUsageFlags::TRANSFER_DST),
			None,
		)?;
		let needs = device.get_buffer_memory_requirements(scratch.buffer);
		let wanted = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
		let kind = (0..gpu.memory.memory_type_count)
			.find(|&i| {
				needs.memory_type_bits & (1 << i) != 0
					&& gpu.memory.memory_types[i as usize]
						.property_flags
						.contains(wanted)
			})
			.ok_or(vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;
		scratch.memory = device.allocate_memory(
			&vk::MemoryAllocateInfo::default()
				.allocation_size(needs.size)
				.memory_type_index(kind),
			None,
		)?;
		device.bind_buffer_memory(scratch.buffer, scratch.memory, 0)?;
		scratch.pool = device.create_command_pool(
			&vk::CommandPoolCreateInfo::default()
				.flags(vk::CommandPoolCreateFlags::TRANSIENT)
				.queue_family_index(gpu.queue_family),
			None,
		)?;
		let commands = device.allocate_command_buffers(
			&vk::CommandBufferAllocateInfo::default()
				.command_pool(scratch.pool)
				.level(vk::CommandBufferLevel::PRIMARY)
				.command_buffer_count(1),
		)?[0];
		device.begin_command_buffer(
			commands,
			&vk::CommandBufferBeginInfo::default()
				.flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
		)?;
		let range = vk::ImageSubresourceRange {
			aspect_mask: vk::ImageAspectFlags::COLOR,
			base_mip_level: 0,
			level_count: 1,
			base_array_layer: layer,
			layer_count: 1,
		};
		let barrier = |old, new, src_access, dst_access| {
			vk::ImageMemoryBarrier::default()
				.image(image)
				.subresource_range(range)
				.old_layout(old)
				.new_layout(new)
				.src_access_mask(src_access)
				.dst_access_mask(dst_access)
				.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
				.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
		};
		// Released images are in COLOR_ATTACHMENT_OPTIMAL, as OpenXR requires, and
		// go back to it for the runtime.
		device.cmd_pipeline_barrier(
			commands,
			vk::PipelineStageFlags::ALL_COMMANDS,
			vk::PipelineStageFlags::TRANSFER,
			vk::DependencyFlags::empty(),
			&[],
			&[],
			&[barrier(
				vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
				vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
				vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::TRANSFER_WRITE,
				vk::AccessFlags::TRANSFER_READ,
			)],
		);
		device.cmd_copy_image_to_buffer(
			commands,
			image,
			vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
			scratch.buffer,
			&[vk::BufferImageCopy {
				buffer_offset: 0,
				buffer_row_length: 0,
				buffer_image_height: 0,
				image_subresource: vk::ImageSubresourceLayers {
					aspect_mask: vk::ImageAspectFlags::COLOR,
					mip_level: 0,
					base_array_layer: layer,
					layer_count: 1,
				},
				image_offset: vk::Offset3D {
					x: offset.x,
					y: offset.y,
					z: 0,
				},
				image_extent: vk::Extent3D {
					width: extent.width,
					height: extent.height,
					depth: 1,
				},
			}],
		);
		device.cmd_pipeline_barrier(
			commands,
			vk::PipelineStageFlags::TRANSFER,
			vk::PipelineStageFlags::ALL_COMMANDS,
			vk::DependencyFlags::empty(),
			&[],
			&[],
			&[barrier(
				vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
				vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
				vk::AccessFlags::TRANSFER_READ,
				vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
			)],
		);
		device.end_command_buffer(commands)?;
		scratch.fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
		device.queue_submit(
			gpu.queue,
			&[vk::SubmitInfo::default().command_buffers(&[commands])],
			scratch.fence,
		)?;
		// A second at most; the copy itself takes a few milliseconds.
		device.wait_for_fences(&[scratch.fence], true, 1_000_000_000)?;
		let pointer = device.map_memory(scratch.memory, 0, size, vk::MemoryMapFlags::empty())?;
		let pixels = std::slice::from_raw_parts(pointer as *const u8, size as usize).to_vec();
		device.unmap_memory(scratch.memory);
		Ok(pixels)
	}
}

/// The installed manifest named `name`, in the user's OpenXR implicit-layer folder.
fn manifest_path(name: &str) -> Option<PathBuf> {
	let data = std::env::var_os("XDG_DATA_HOME")
		.map(PathBuf::from)
		.filter(|path| path.is_absolute())
		.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))?;
	Some(data.join("openxr/1/api_layers/implicit.d").join(name))
}

const MANIFEST: &str = "jarvis_vr_capture.json";
/// What the layer was called while it lived in poibox; never load both.
const OLD_MANIFEST: &str = "poibox_vr_capture.json";

fn remove(name: &str) -> std::io::Result<()> {
	match manifest_path(name).map(std::fs::remove_file) {
		Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}

/// Installs `library` (this crate built as a cdylib) as an implicit OpenXR layer for
/// this user. VR apps load it the next time they start.
pub fn install(library: &std::path::Path) -> std::io::Result<()> {
	use std::io::{Error, ErrorKind};
	let home = std::env::var_os("HOME")
		.ok_or_else(|| Error::new(ErrorKind::NotFound, "No home folder"))?;
	// A stable copy: the AppImage's own path changes every run.
	let installed = PathBuf::from(home).join(".local/share/poibox/openxr/libjarvis_vr_capture.so");
	std::fs::create_dir_all(installed.parent().unwrap_or(&installed))?;
	// Renamed into place, so a VR app that has the old copy loaded keeps it intact.
	let partial = installed.with_extension("so.part");
	std::fs::copy(library, &partial)?;
	std::fs::rename(&partial, &installed)?;
	remove(OLD_MANIFEST)?;
	let manifest =
		manifest_path(MANIFEST).ok_or_else(|| Error::new(ErrorKind::NotFound, "No data folder"))?;
	std::fs::create_dir_all(manifest.parent().unwrap_or(&manifest))?;
	let text = format!(
		r#"{{
	"file_format_version": "1.0.0",
	"api_layer": {{
		"name": "{LAYER_NAME}",
		"library_path": {path:?},
		"api_version": "1.0",
		"implementation_version": "1",
		"description": "Jarvis: copies the left eye when asked to look",
		"disable_environment": "DISABLE_JARVIS_VR_CAPTURE"
	}}
}}
"#,
		path = installed.to_string_lossy()
	);
	std::fs::write(manifest, text)
}

/// Removes the manifest, so VR apps stop loading the layer from their next start.
pub fn uninstall() -> std::io::Result<()> {
	remove(OLD_MANIFEST)?;
	remove(MANIFEST)
}

/// Whether a VR app with the layer drew a frame in the last few seconds. False in
/// desktop mode, and for VR apps started before the layer was installed.
pub fn vr_active() -> bool {
	capture_dir()
		.and_then(|dir| std::fs::metadata(dir.join(ALIVE)).ok())
		.and_then(|meta| meta.modified().ok())
		.and_then(|at| at.elapsed().ok())
		.is_some_and(|age| age < std::time::Duration::from_secs(5))
}

/// Asks the layer for the left eye and waits up to `timeout` for it. Blocks.
pub fn request(timeout: std::time::Duration) -> Result<Frame, String> {
	let dir = capture_dir().ok_or("No home folder")?;
	std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
	for stale in [FRAME, ERROR] {
		let _ = std::fs::remove_file(dir.join(stale));
	}
	std::fs::write(dir.join(REQUEST), b"").map_err(|e| e.to_string())?;
	let started = std::time::Instant::now();
	while started.elapsed() < timeout {
		if let Ok(why) = std::fs::read_to_string(dir.join(ERROR)) {
			let _ = std::fs::remove_file(dir.join(ERROR));
			return Err(why);
		}
		if let Ok(bytes) = std::fs::read(dir.join(FRAME)) {
			let _ = std::fs::remove_file(dir.join(FRAME));
			return Frame::decode(bytes)
				.ok_or_else(|| "The captured frame was damaged.".to_owned());
		}
		std::thread::sleep(std::time::Duration::from_millis(20));
	}
	// Left behind, a request would capture whenever a VR app next starts.
	let _ = std::fs::remove_file(dir.join(REQUEST));
	Err("No VR frame arrived. Restart VRChat after turning on screenshots, and make sure it is running in VR.".to_owned())
}
