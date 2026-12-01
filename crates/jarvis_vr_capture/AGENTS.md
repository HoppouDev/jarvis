# jarvis_vr_capture

An implicit OpenXR API layer (cdylib) that copies the left eye of a VR app's
last submitted frame on request, for Jarvis's `screenshot` tool, on Linux
(Vulkan sessions) and Windows (D3D11 sessions). The rlib half holds the shared
file protocol and install helpers.

- Windows: `capture_dir()` is `%LOCALAPPDATA%\poibox\vr-capture`. `install`
  copies the DLL and writes its manifest in `%LOCALAPPDATA%\poibox\openxr`,
  then lists the manifest under
  `HKCU\Software\Khronos\OpenXR\1\ApiLayers\Implicit` (value 0, enabled:
  `registry.rs`); `uninstall` unlists it. A loaded DLL can't be replaced but
  can be renamed, so `replace` moves the old copy to `.old`/`.oldN` and
  deletes earlier ones nothing has loaded. `d3d11.rs`: the session's
  `GraphicsBindingD3D11KHR` device is kept with a reference of our own (as an
  address, as the state must be `Send`); the copy goes through a staging
  texture on the device's immediate context (`CopySubresourceRegion` of mip 0
  of the eye's array slice, then `Map`), on the thread calling `xrEndFrame`,
  which for D3D11 apps is the render thread. Multisampled images are refused.
  DXGI formats are mapped to the matching `VkFormat` (`vk_format_of_dxgi`) so
  `Frame` has one format kind. VRChat on Windows only loads the layer in
  OpenXR mode; through SteamVR's OpenVR there is no OpenXR session at all. Not
  tested live; `cargo xwin build --target x86_64-pc-windows-msvc` builds the
  DLL and exports `xrNegotiateLoaderApiLayerInterface`.
- Stacks: VRChat on Proton, then xrizer (OpenVR to OpenXR, Vulkan only), then
  WiVRn (Monado, out-of-process compositor); tested live. Or VRChat in its
  native OpenXR mode: Proton's wineopenxr turns the D3D11 session into a host
  Vulkan one (`GRAPHICS_BINDING_VULKAN2_KHR` has the same structure type),
  which the layer handles the same way; one array swapchain or one per eye
  both work, as view 0 names its own swapchain. Not tested live; as recalled,
  not checked in Proton's source, wineopenxr transitions DXVK's images to
  `COLOR_ATTACHMENT_OPTIMAL` before release and locks DXVK's submission queue
  around `xrEndFrame`, like the xrizer path. Steam needs
  `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES=1` for either. WiVRn's D-Bus
  interface has no frame readback, so the copy happens in the app's process.
- `install(library)` copies the library to
  `~/.local/share/poibox/openxr/libjarvis_vr_capture.so` (renamed into place;
  the AppImage path changes every run) and writes
  `$XDG_DATA_HOME/openxr/1/api_layers/implicit.d/jarvis_vr_capture.json`
  (`disable_environment`: `DISABLE_JARVIS_VR_CAPTURE`). Both it and
  `uninstall()` delete `poibox_vr_capture.json`, the manifest from when the
  layer lived in poibox, so apps never load two copies. On-disk folders keep
  poibox's names (first host), so existing installs and keys carry over. Apps
  load the layer at `xrCreateInstance`, so VRChat must restart. A sandbox that
  hides the home folder (the user's bubblewrap `vrwrapper`) must bind
  `~/.local/share/openxr` and `~/.local/share/poibox/openxr` read-only and
  `~/.cache/poibox/vr-capture` writable, or the layer never loads and
  screenshots fall back to the desktop window. Steam's
  pressure-vessel container shares the home folder and runs VRChat on the host's
  glibc, so a host-built library loads.
- Protocol in `capture_dir()` (`~/.cache/poibox/vr-capture`): `request()`
  writes `request` and waits up to its timeout for `eye.raw` (`PXR1`, width,
  height, `VkFormat`, RGBA/BGRA pixels) or `eye.err`, and removes a request
  left behind on timeout. Files are written as `.part` and renamed.
- Hooks: `xrCreateSession` records the Vulkan binding (sessions with
  `XR_EXTX_overlay`, such as WayVR's, and non-Vulkan sessions are ignored).
  `xrCreateSwapchain` adds `TRANSFER_SRC` to colour swapchains (xrizer asks
  only for colour attachment and transfer destination), retrying without it if
  the runtime refuses. Acquire and release track the last released image.
  `xrEndFrame` stats the request file (one syscall per frame) and, when
  present, copies view 0 of the first projection layer (rect and array index,
  xrizer uses one array swapchain with a layer per eye) to a host-visible
  buffer, then writes it on a new thread.
- The copy runs inside `xrEndFrame` on the app's queue. xrizer calls it from
  `PostPresentHandoff`. As far as recalled (not checked in Proton's source),
  Proton holds DXVK's submission-queue lock around that call, so no other
  thread submits meanwhile. Released images are in `COLOR_ATTACHMENT_OPTIMAL`
  (xrizer's render pass and OpenXR require it). The copy transitions to
  `TRANSFER_SRC_OPTIMAL` and back, waits on a fence (1 s at most) and stalls
  only the captured frame. On timeout the scratch objects are leaked, not
  freed under the GPU.
- `xrEndFrame` also touches `vr.alive` in `capture_dir()` at most once a
  second for a tracked session; `vr_active()` (age under 5 s) is how Jarvis
  picks VR over the desktop window without waiting out a request. Layers
  installed before this never touch it, so Jarvis falls back to the desktop
  window until the layer is reinstalled and VRChat restarted.
- Every hook runs its own logic under `catch_unwind` and always calls the next
  layer, so a bug cannot unwind into or crash the app. One runtime per
  process: the next layer's functions are stored once.
- `Frame::into_rgba` accepts `R8G8B8A8`/`B8G8R8A8` (UNORM or SRGB); other
  formats (16-bit float HDR) are refused with their Vulkan number.
