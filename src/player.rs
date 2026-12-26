use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionEffectGroup,
    IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFDXGIDeviceManager,
    IMFMediaEngineClassFactory, IMFMediaEngineEx, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_EVENT_CANPLAY,
    MF_MEDIA_ENGINE_EVENT_ERROR, MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY,
    MF_MEDIA_ENGINE_EVENT_FORMATCHANGE, MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA,
    MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFVideoNormalizedRect,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::{BSTR, IUnknown, Interface, Result, implement};

pub const WM_APP_MEDIA_EVENT: u32 = WM_APP + 1;
pub const CROSSFADE_DURATION_SECS: f64 = 0.4;

/// Pack a player ID and Media Engine event ID into `WPARAM`.
pub fn pack_media_event(player_id: u32, event: u32) -> WPARAM {
    WPARAM(((player_id as usize) << 16) | ((event as usize) & 0xFFFF))
}

/// Unpack `(player_id, event)` from `WPARAM`.
pub fn unpack_media_event(wparam: WPARAM) -> (u32, i32) {
    let raw = wparam.0;
    ((raw >> 16) as u32, (raw & 0xFFFF) as i32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaEventOutcome {
    None,
    Loaded,
    FirstFrameReady,
    Error(usize),
}

#[derive(Debug, Clone, Copy)]
pub struct MonitorTarget {
    pub hwnd: HWND,
    pub width: i32,
    pub height: i32,
}

#[implement(IMFMediaEngineNotify)]
struct MediaEngineNotify {
    notify_hwnd: HWND,
    player_id: u32,
}

impl IMFMediaEngineNotify_Impl for MediaEngineNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, _param2: u32) -> Result<()> {
        // SAFETY: `EventNotify` runs on an MF worker thread; posting to `notify_hwnd` marshals events to the UI thread.
        unsafe {
            let _ = PostMessageW(
                Some(self.notify_hwnd),
                WM_APP_MEDIA_EVENT,
                pack_media_event(self.player_id, event),
                LPARAM(param1 as isize),
            );
        }
        Ok(())
    }
}

/// Shared D3D11 + DXGI + DirectComposition context reused by all players and monitor targets.
pub struct GraphicsContext {
    dcomp_device: IDCompositionDevice,
    dxgi_manager: IMFDXGIDeviceManager,
    _d3d_device: ID3D11Device,
    targets: Vec<TargetSlot>,
}

struct TargetSlot {
    _target: IDCompositionTarget,
    root_visual: IDCompositionVisual,
    width: i32,
    height: i32,
}

impl GraphicsContext {
    pub fn new(monitors: &[MonitorTarget]) -> Result<Self> {
        let d3d_device = create_video_d3d11_device()?;
        enable_multithread_protection(&d3d_device)?;
        let dxgi_manager = create_dxgi_device_manager(&d3d_device)?;
        let dcomp_device = create_dcomp_device(&d3d_device)?;

        let mut ctx = Self {
            dcomp_device,
            dxgi_manager,
            _d3d_device: d3d_device,
            targets: Vec::new(),
        };
        ctx.rebind_targets(monitors)?;
        Ok(ctx)
    }

    /// Rebuilds DirectComposition targets and root visuals for the current monitor windows.
    pub fn rebind_targets(&mut self, monitors: &[MonitorTarget]) -> Result<()> {
        self.targets.clear();
        for mon in monitors {
            let (target, root_visual) = create_dcomp_target_and_root(&self.dcomp_device, mon.hwnd)?;
            self.targets.push(TargetSlot {
                _target: target,
                root_visual,
                width: mon.width.max(1),
                height: mon.height.max(1),
            });
        }
        commit_dcomp(&self.dcomp_device)
    }

    /// Replaces all monitor visuals with a single active player at full opacity.
    pub fn show_single(&mut self, player: &mut VideoPlayer) -> Result<()> {
        self.clear_all_targets();
        player.attach_to_targets(&self.dcomp_device, &self.targets, None)?;
        commit_dcomp(&self.dcomp_device)
    }

    /// Starts a 400 ms DirectComposition opacity crossfade from `old` to `incoming` across all monitors.
    pub fn start_crossfade(
        &mut self,
        old: &mut VideoPlayer,
        incoming: &mut VideoPlayer,
    ) -> Result<()> {
        self.clear_all_targets();
        // Put old player underneath (full opacity), then incoming on top with 0 -> 1 opacity animation.
        old.attach_to_targets(&self.dcomp_device, &self.targets, None)?;
        let effect = create_fade_in_effect(&self.dcomp_device, CROSSFADE_DURATION_SECS)?;
        incoming.attach_to_targets(&self.dcomp_device, &self.targets, Some(&effect))?;
        commit_dcomp(&self.dcomp_device)
    }

    /// Finalizes a crossfade by clearing the old player's visuals and removing the opacity effect from `active`.
    pub fn finish_crossfade(
        &mut self,
        old: &mut VideoPlayer,
        active: &mut VideoPlayer,
    ) -> Result<()> {
        old.detach_from_targets(&self.targets);
        active.clear_effect();
        commit_dcomp(&self.dcomp_device)
    }

    fn clear_all_targets(&self) {
        for slot in &self.targets {
            // SAFETY: Clears all child layer visuals on this monitor's root visual.
            unsafe {
                let _ = slot.root_visual.RemoveAllVisuals();
            }
        }
    }
}

struct BoundLayer {
    layer_visual: IDCompositionVisual,
    content_visual: IDCompositionVisual,
}

/// Hardware-accelerated video player backed by `IMFMediaEngineEx` in windowless swapchain mode.
pub struct VideoPlayer {
    pub id: u32,
    engine: IMFMediaEngineEx,
    _notify: IMFMediaEngineNotify,
    surface: Option<IUnknown>,
    layers: Vec<BoundLayer>,
    effect_group: Option<IDCompositionEffectGroup>,
    stream_width: u32,
    stream_height: u32,
    loaded: bool,
    first_frame_ready: bool,
    is_paused: bool,
}

impl VideoPlayer {
    /// Creates a new media engine sharing the GPU device in `gfx`.
    pub fn new(id: u32, gfx: &GraphicsContext, notify_hwnd: HWND) -> Result<Self> {
        let notify: IMFMediaEngineNotify = MediaEngineNotify {
            notify_hwnd,
            player_id: id,
        }
        .into();
        let engine = create_media_engine(&gfx.dxgi_manager, &notify)?;
        configure_engine(&engine)?;

        Ok(Self {
            id,
            engine,
            _notify: notify,
            surface: None,
            layers: Vec::new(),
            effect_group: None,
            stream_width: 0,
            stream_height: 0,
            loaded: false,
            first_frame_ready: false,
            is_paused: false,
        })
    }

    /// Loads a video file into this media engine.
    pub fn set_source(&mut self, video_path: &Path) -> Result<()> {
        let source_bstr = BSTR::from(video_path.to_string_lossy().as_ref());
        self.loaded = false;
        self.first_frame_ready = false;
        self.surface = None;
        self.stream_width = 0;
        self.stream_height = 0;
        // SAFETY: `engine` is valid and `source_bstr` is a valid BSTR path.
        unsafe {
            self.engine.SetSource(&source_bstr)?;
        }
        Ok(())
    }

    /// Pauses or resumes playback if the desired state changed.
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.is_paused == paused {
            return Ok(());
        }
        self.is_paused = paused;
        if !self.loaded {
            return Ok(());
        }
        // SAFETY: `engine` is initialized and loaded.
        unsafe {
            if paused {
                self.engine.Pause()?;
            } else {
                self.engine.Play()?;
            }
        }
        Ok(())
    }

    /// Returns whether the first frame has been decoded and is ready to display.
    pub fn is_first_frame_ready(&self) -> bool {
        self.first_frame_ready
    }

    /// Processes a Media Engine notification forwarded to the UI thread.
    pub fn handle_media_event(
        &mut self,
        gfx: &GraphicsContext,
        event: i32,
        param1: usize,
        autoplay_when_loaded: bool,
    ) -> Result<MediaEventOutcome> {
        if event == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 {
            self.loaded = true;
            self.update_stream_and_surface(gfx)?;
            if autoplay_when_loaded && !self.is_paused {
                // SAFETY: `engine` is initialized and metadata is loaded.
                unsafe { self.engine.Play()? };
            }
            return Ok(MediaEventOutcome::Loaded);
        } else if event == MF_MEDIA_ENGINE_EVENT_FORMATCHANGE.0 {
            self.surface = None;
            self.update_stream_and_surface(gfx)?;
            self.refresh_layer_contents(&gfx.dcomp_device, &gfx.targets)?;
        } else if event == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 && self.surface.is_none() {
            self.update_stream_and_surface(gfx)?;
            self.refresh_layer_contents(&gfx.dcomp_device, &gfx.targets)?;
        } else if event == MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0 {
            self.first_frame_ready = true;
            if self.surface.is_none() {
                self.update_stream_and_surface(gfx)?;
                self.refresh_layer_contents(&gfx.dcomp_device, &gfx.targets)?;
            }
            return Ok(MediaEventOutcome::FirstFrameReady);
        } else if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 {
            self.loaded = false;
            return Ok(MediaEventOutcome::Error(param1));
        }
        Ok(MediaEventOutcome::None)
    }

    fn update_stream_and_surface(&mut self, gfx: &GraphicsContext) -> Result<()> {
        let (sw, sh) = self.query_stream_size(&gfx.targets);
        self.stream_width = sw;
        self.stream_height = sh;

        let src = MFVideoNormalizedRect {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        };
        let dst = RECT {
            left: 0,
            top: 0,
            right: sw as i32,
            bottom: sh as i32,
        };
        // SAFETY: `src` and `dst` point to valid stack structs for `UpdateVideoStream`.
        unsafe {
            self.engine
                .UpdateVideoStream(Some(&src), Some(&dst), None)?;
        }

        if self.surface.is_none() {
            if let Some(handle) = get_video_swapchain_handle(&self.engine) {
                self.surface = Some(wrap_swapchain_handle(&gfx.dcomp_device, handle)?);
            }
        }
        Ok(())
    }

    fn query_stream_size(&self, targets: &[TargetSlot]) -> (u32, u32) {
        let mut vw = 0u32;
        let mut vh = 0u32;
        // SAFETY: `vw` and `vh` are valid mutable `u32` pointers.
        let got_size = unsafe {
            self.engine
                .GetNativeVideoSize(Some(&mut vw), Some(&mut vh))
        };
        if got_size.is_ok() && vw > 0 && vh > 0 {
            return (vw, vh);
        }
        let max_w = targets.iter().map(|t| t.width.max(1) as u32).max().unwrap_or(1920);
        let max_h = targets.iter().map(|t| t.height.max(1) as u32).max().unwrap_or(1080);
        (max_w, max_h)
    }

    fn attach_to_targets(
        &mut self,
        dcomp_device: &IDCompositionDevice,
        targets: &[TargetSlot],
        effect: Option<&IDCompositionEffectGroup>,
    ) -> Result<()> {
        self.layers.clear();
        self.effect_group = effect.cloned();

        for slot in targets {
            let (layer_visual, content_visual) =
                create_layer_pair(dcomp_device, slot.width, slot.height)?;
            if let Some(fx) = effect {
                // SAFETY: `fx` belongs to `dcomp_device` and drives opacity for all monitors together.
                unsafe {
                    layer_visual.SetEffect(fx)?;
                }
            }
            if let Some(surface) = &self.surface {
                bind_surface_to_visual(
                    dcomp_device,
                    &content_visual,
                    surface,
                    self.stream_width,
                    self.stream_height,
                    slot.width,
                    slot.height,
                )?;
            }
            // SAFETY: Adds `layer_visual` at the top of this monitor's root visual stack.
            unsafe {
                slot.root_visual.AddVisual(&layer_visual, true, None)?;
            }
            self.layers.push(BoundLayer {
                layer_visual,
                content_visual,
            });
        }
        Ok(())
    }

    fn refresh_layer_contents(
        &self,
        dcomp_device: &IDCompositionDevice,
        targets: &[TargetSlot],
    ) -> Result<()> {
        let Some(surface) = &self.surface else {
            return Ok(());
        };
        if self.layers.is_empty() {
            return Ok(());
        }
        for (layer, slot) in self.layers.iter().zip(targets.iter()) {
            bind_surface_to_visual(
                dcomp_device,
                &layer.content_visual,
                surface,
                self.stream_width,
                self.stream_height,
                slot.width,
                slot.height,
            )?;
        }
        commit_dcomp(dcomp_device)
    }

    fn clear_effect(&mut self) {
        for layer in &self.layers {
            // SAFETY: Removing the effect group leaves the visual at opaque 1.0 opacity.
            unsafe {
                let _ = layer.layer_visual.SetEffect(None);
            }
        }
        self.effect_group = None;
    }

    fn detach_from_targets(&mut self, targets: &[TargetSlot]) {
        for (layer, slot) in self.layers.iter().zip(targets.iter()) {
            // SAFETY: Detaches surface and removes this player's layer visual from the root.
            unsafe {
                let _ = layer.content_visual.SetContent(None);
                let _ = slot.root_visual.RemoveVisual(&layer.layer_visual);
            }
        }
        self.layers.clear();
        self.effect_group = None;
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        // SAFETY: Clear visual content and shut down `IMFMediaEngineEx` cleanly to free GPU/CPU resources.
        unsafe {
            for layer in &self.layers {
                let _ = layer.content_visual.SetContent(None);
            }
            let _ = self.engine.Shutdown();
        }
    }
}

/// Computes aspect-fill `(scale, offset_x, offset_y)` to cover `target_w x target_h` with `src_w x src_h`.
fn compute_cover_transform(src_w: u32, src_h: u32, target_w: i32, target_h: i32) -> (f32, f32, f32) {
    if src_w == 0 || src_h == 0 || target_w <= 0 || target_h <= 0 {
        return (1.0, 0.0, 0.0);
    }
    let sw = src_w as f32;
    let sh = src_h as f32;
    let tw = target_w as f32;
    let th = target_h as f32;
    let scale = (tw / sw).max(th / sh);
    let offset_x = (tw - sw * scale) * 0.5;
    let offset_y = (th - sh * scale) * 0.5;
    (scale, offset_x, offset_y)
}

fn create_video_d3d11_device() -> Result<ID3D11Device> {
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device = None;
    // SAFETY: Standard D3D11 hardware device creation with BGRA and Video flags for MF + DComp interop.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    Ok(device.expect("D3D11CreateDevice succeeded without returning device"))
}

fn enable_multithread_protection(device: &ID3D11Device) -> Result<()> {
    let multithread: ID3D11Multithread = device.cast()?;
    // SAFETY: Enables thread-safe D3D11 access across Media Foundation decoding threads and UI thread.
    unsafe {
        let _ = multithread.SetMultithreadProtected(true);
    }
    Ok(())
}

fn create_dxgi_device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager> {
    let mut reset_token = 0u32;
    let mut manager = None;
    // SAFETY: `reset_token` and `manager` are valid out-pointers.
    unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)? };
    let manager = manager.expect("MFCreateDXGIDeviceManager succeeded without returning manager");
    // SAFETY: Associates our multithread-protected `ID3D11Device` with the DXGI device manager.
    unsafe { manager.ResetDevice(device, reset_token)? };
    Ok(manager)
}

fn create_dcomp_device(device: &ID3D11Device) -> Result<IDCompositionDevice> {
    let dxgi_device: IDXGIDevice = device.cast()?;
    // SAFETY: `dxgi_device` is a valid `IDXGIDevice` created on the same hardware adapter.
    unsafe { DCompositionCreateDevice(&dxgi_device) }
}

fn create_dcomp_target_and_root(
    dcomp_device: &IDCompositionDevice,
    target_hwnd: HWND,
) -> Result<(IDCompositionTarget, IDCompositionVisual)> {
    // SAFETY: `target_hwnd` is a valid HWND owned by this process.
    unsafe {
        let root = dcomp_device.CreateVisual()?;
        let target = dcomp_device.CreateTargetForHwnd(target_hwnd, true)?;
        target.SetRoot(&root)?;
        Ok((target, root))
    }
}

fn create_layer_pair(
    dcomp_device: &IDCompositionDevice,
    width: i32,
    height: i32,
) -> Result<(IDCompositionVisual, IDCompositionVisual)> {
    // SAFETY: Creates a clipped layer visual hosting a child content visual.
    unsafe {
        let layer = dcomp_device.CreateVisual()?;
        let content = dcomp_device.CreateVisual()?;
        let clip = dcomp_device.CreateRectangleClip()?;
        clip.SetLeft2(0.0)?;
        clip.SetTop2(0.0)?;
        clip.SetRight2(width.max(1) as f32)?;
        clip.SetBottom2(height.max(1) as f32)?;
        layer.SetClip(&clip)?;
        layer.AddVisual(&content, true, None)?;
        Ok((layer, content))
    }
}

fn bind_surface_to_visual(
    dcomp_device: &IDCompositionDevice,
    content_visual: &IDCompositionVisual,
    surface: &IUnknown,
    src_w: u32,
    src_h: u32,
    target_w: i32,
    target_h: i32,
) -> Result<()> {
    let (scale, offset_x, offset_y) = compute_cover_transform(src_w, src_h, target_w, target_h);
    // SAFETY: Applies uniform aspect-fill scale and centering offset to `content_visual`.
    unsafe {
        let scale_tx = dcomp_device.CreateScaleTransform()?;
        scale_tx.SetScaleX2(scale)?;
        scale_tx.SetScaleY2(scale)?;
        content_visual.SetTransform(&scale_tx)?;
        content_visual.SetOffsetX2(offset_x)?;
        content_visual.SetOffsetY2(offset_y)?;
        content_visual.SetContent(surface)?;
    }
    Ok(())
}

fn create_fade_in_effect(
    dcomp_device: &IDCompositionDevice,
    duration_secs: f64,
) -> Result<IDCompositionEffectGroup> {
    let slope = (1.0 / duration_secs) as f32;
    // SAFETY: Creates a linear 0.0 -> 1.0 DirectComposition opacity animation over `duration_secs`.
    unsafe {
        let anim = dcomp_device.CreateAnimation()?;
        anim.AddCubic(0.0, 0.0, slope, 0.0, 0.0)?;
        anim.End(duration_secs, 1.0)?;

        let effect = dcomp_device.CreateEffectGroup()?;
        effect.SetOpacity(&anim)?;
        Ok(effect)
    }
}

fn commit_dcomp(dcomp_device: &IDCompositionDevice) -> Result<()> {
    // SAFETY: `dcomp_device` is valid.
    unsafe { dcomp_device.Commit() }
}

fn create_media_engine(
    dxgi_manager: &IMFDXGIDeviceManager,
    notify: &IMFMediaEngineNotify,
) -> Result<IMFMediaEngineEx> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Allocates an `IMFAttributes` store with initial capacity 3.
    unsafe { MFCreateAttributes(&mut attrs, 3)? };
    let attrs = attrs.expect("MFCreateAttributes succeeded without returning store");

    // SAFETY: All attribute values match Media Engine's documented expected types.
    unsafe {
        attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, dxgi_manager)?;
        attrs.SetUINT32(
            &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        )?;
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, notify)?;
    }

    // SAFETY: COM is initialized on this thread; `CLSID_MFMediaEngineClassFactory` is a system in-proc class.
    let factory: IMFMediaEngineClassFactory =
        unsafe { CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)? };
    // SAFETY: Creates a Media Engine instance configured with our attributes.
    let engine = unsafe { factory.CreateInstance(0, &attrs)? };
    engine.cast()
}

fn configure_engine(engine: &IMFMediaEngineEx) -> Result<()> {
    // SAFETY: `engine` is valid and not yet shut down.
    unsafe {
        engine.EnableWindowlessSwapchainMode(true)?;
        engine.SetLoop(true)?;
        engine.SetMuted(true)?;
    }
    Ok(())
}

fn get_video_swapchain_handle(engine: &IMFMediaEngineEx) -> Option<HANDLE> {
    // SAFETY: Windowless swapchain mode was enabled prior to calling `GetVideoSwapchainHandle`.
    let handle = unsafe { engine.GetVideoSwapchainHandle().ok()? };
    if handle.is_invalid() || handle.0.is_null() {
        None
    } else {
        Some(handle)
    }
}

fn wrap_swapchain_handle(dcomp_device: &IDCompositionDevice, handle: HANDLE) -> Result<IUnknown> {
    // SAFETY: `handle` is a shared swapchain handle returned by `GetVideoSwapchainHandle`; closing it
    // afterwards releases our handle reference without affecting the DirectComposition surface.
    let surface_res = unsafe { dcomp_device.CreateSurfaceFromHandle(handle) };
    // SAFETY: Releases the kernel handle returned by `GetVideoSwapchainHandle`.
    unsafe {
        let _ = CloseHandle(handle);
    }
    surface_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::MediaFoundation::{
        MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    };
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
        PostQuitMessage, RegisterClassExW, TranslateMessage, WINDOW_EX_STYLE, WNDCLASSEXW,
        WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    #[test]
    fn event_pack_roundtrip() {
        let wp = pack_media_event(42, MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0 as u32);
        let (id, evt) = unpack_media_event(wp);
        assert_eq!(id, 42);
        assert_eq!(evt, MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY.0);
    }

    #[test]
    fn cover_transform_handles_portrait_and_landscape() {
        let (s, ox, oy) = compute_cover_transform(1920, 1080, 1920, 1080);
        assert!((s - 1.0).abs() < 1e-5);
        assert!(ox.abs() < 1e-4 && oy.abs() < 1e-4);

        let (s, ox, oy) = compute_cover_transform(1920, 1080, 1080, 1920);
        assert!((s - (1920.0 / 1080.0)).abs() < 1e-4);
        assert!(ox < -1000.0 && oy.abs() < 1e-4);

        let (s, ox, oy) = compute_cover_transform(1080, 1920, 1920, 1080);
        assert!((s - (1920.0 / 1080.0)).abs() < 1e-4);
        assert!(ox.abs() < 1e-4 && oy < -1000.0);
    }

    #[test]
    fn crossfade_and_multi_target_playback() {
        // SAFETY: Test-only COM, MF, and hidden Win32 window setup on this thread.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED)
                .ok()
                .expect("CoInitializeEx");
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).expect("MFStartup");

            unsafe extern "system" fn test_wnd_proc(
                hwnd: HWND,
                msg: u32,
                wparam: WPARAM,
                lparam: LPARAM,
            ) -> windows::Win32::Foundation::LRESULT {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }

            let hinst: windows::Win32::Foundation::HINSTANCE =
                GetModuleHandleW(None).expect("GetModuleHandleW").into();
            let cls = w!("LiveWallpaperPlayerTestWin4");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinst,
                lpszClassName: cls,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);

            let hwnd1 = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                cls,
                w!("t1"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                640,
                360,
                None,
                None,
                Some(hinst),
                None,
            )
            .expect("hwnd1");
            let hwnd2 = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                cls,
                w!("t2"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                360,
                640,
                None,
                None,
                Some(hinst),
                None,
            )
            .expect("hwnd2");

            let monitors = [
                MonitorTarget {
                    hwnd: hwnd1,
                    width: 640,
                    height: 360,
                },
                MonitorTarget {
                    hwnd: hwnd2,
                    width: 360,
                    height: 640,
                },
            ];
            let mut gfx = GraphicsContext::new(&monitors).expect("GraphicsContext::new");

            let video = std::env::current_dir().unwrap().join("assets/test-loop.mp4");
            let mut p1 = VideoPlayer::new(1, &gfx, hwnd1).expect("p1");
            p1.set_source(&video).expect("p1 set_source");
            gfx.show_single(&mut p1).expect("show_single");

            let mut p2 = VideoPlayer::new(2, &gfx, hwnd1).expect("p2");
            p2.set_source(&video).expect("p2 set_source");

            let mut p1_ready = false;
            let mut p2_ready = false;
            let mut msg = MSG::default();
            let start = std::time::Instant::now();
            while start.elapsed().as_secs() < 5 {
                if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    break;
                }
                if msg.message == WM_APP_MEDIA_EVENT {
                    let (id, evt) = unpack_media_event(msg.wParam);
                    let param = msg.lParam.0 as usize;
                    let target = if id == 1 { &mut p1 } else { &mut p2 };
                    let outcome = target
                        .handle_media_event(&gfx, evt, param, true)
                        .expect("handle_media_event");
                    if outcome == MediaEventOutcome::FirstFrameReady {
                        if id == 1 {
                            p1_ready = true;
                        } else {
                            p2_ready = true;
                        }
                        if p1_ready && p2_ready {
                            PostQuitMessage(0);
                        }
                    } else if let MediaEventOutcome::Error(code) = outcome {
                        panic!("MediaEngine error on player {id}: {code}");
                    }
                } else {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            assert!(p1_ready && p2_ready, "both players must reach FIRSTFRAMEREADY");
            assert!(p1.surface.is_some() && p2.surface.is_some());

            // Verify 400 ms crossfade + finish + multi-target rebind.
            gfx.start_crossfade(&mut p1, &mut p2).expect("start_crossfade");
            gfx.finish_crossfade(&mut p1, &mut p2).expect("finish_crossfade");
            drop(p1);

            gfx.rebind_targets(&monitors).expect("rebind_targets");
            gfx.show_single(&mut p2).expect("show_single after rebind");
            drop(p2);
            drop(gfx);

            let _ = DestroyWindow(hwnd1);
            let _ = DestroyWindow(hwnd2);
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}
