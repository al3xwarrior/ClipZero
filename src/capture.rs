//! Windows Graphics Capture (WGC) of a window or monitor into a GPU texture.
//!
//! Each captured frame is copied GPU-to-GPU into the shared `latest` texture;
//! nothing is read back to the CPU. The encoder samples it at its own fixed
//! frame rate. No code is injected into the captured process.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HMODULE, HWND},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice},
            Gdi::{GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
    core::{IInspectable, Interface, Result},
};

/// D3D11 device shared by capture and encoding, so frames never cross devices.
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    pub fn new() -> Result<Self> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                // VIDEO_SUPPORT is required by the video processor and Media Foundation.
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device: ID3D11Device = device.unwrap();
        // Capture callbacks, our encoder thread and the encoder MFT all use the immediate context.
        let _ = unsafe { device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true) };
        Ok(Self { device, context: context.unwrap() })
    }
}

/// What to capture. Handles are stored as integers so the value can cross threads.
#[derive(Clone, Copy, Debug)]
pub enum Target {
    Window(isize),
    Monitor(isize),
}

impl Target {
    /// Pixel size of the monitor the target is on; used as the recording resolution.
    pub fn monitor_size(&self) -> (u32, u32) {
        let monitor = match *self {
            Target::Monitor(m) => HMONITOR(m as _),
            Target::Window(w) => unsafe { MonitorFromWindow(HWND(w as _), MONITOR_DEFAULTTONEAREST) },
        };
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = unsafe { GetMonitorInfoW(monitor, &mut info) };
        let r = info.rcMonitor;
        ((r.right - r.left).max(2) as u32, (r.bottom - r.top).max(2) as u32)
    }
}

/// A generation number no other captured texture has had in this process, so the encoder
/// notices a new texture also when a session switches to another capture (desktop mode).
fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The most recent captured frame. Replaced (with a new generation) when the
/// captured window changes size.
pub struct Latest {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
}

pub struct Capture {
    pub latest: Arc<Mutex<Latest>>,
    pub frames_captured: Arc<AtomicU64>,
    /// Set when the captured window or monitor goes away.
    pub closed: Arc<AtomicBool>,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    _item: GraphicsCaptureItem,
}

pub(crate) fn create_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    Ok(tex.unwrap())
}

/// The latest frame as (width, height, tightly packed BGRA rows), for a screenshot.
pub fn read_back(gpu: &Gpu, latest: &Mutex<Latest>) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let (staging, w, h) = {
            // Only D3D calls under the lock (see session.rs); the copy is queued like the encoder's.
            let l = latest.lock().unwrap();
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            l.texture.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut tex = None;
            gpu.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.unwrap();
            gpu.context.CopyResource(&tex, &l.texture);
            (tex, l.width, l.height)
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let row = w as usize * 4;
        let mut out = Vec::with_capacity(row * h as usize);
        for y in 0..h as usize {
            out.extend_from_slice(std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row));
        }
        gpu.context.Unmap(&staging, 0);
        Ok((w, h, out))
    }
}

impl Capture {
    pub fn start(gpu: &Gpu, target: Target, fps: u32) -> Result<Self> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe {
            match target {
                Target::Window(w) => interop.CreateForWindow(HWND(w as _))?,
                Target::Monitor(m) => interop.CreateForMonitor(HMONITOR(m as _))?,
            }
        };
        let size = item.Size()?;
        let (w, h) = (size.Width.max(1) as u32, size.Height.max(1) as u32);
        let latest = Arc::new(Mutex::new(Latest { texture: create_texture(&gpu.device, w, h)?, width: w, height: h, generation: next_generation() }));

        let d3d: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&gpu.device.cast::<IDXGIDevice>()?)? }.cast()?;
        let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, format, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        // Not available on every Windows 10 build; recording still works without them.
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetMinUpdateInterval(TimeSpan { duration: 10_000_000 / fps.max(1) as i64 });

        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }))?;

        let frames_captured = Arc::new(AtomicU64::new(0));
        let (ctx, shared, counter) = (gpu.context.clone(), latest.clone(), frames_captured.clone());
        pool.FrameArrived(&TypedEventHandler::new(move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
            let Some(pool) = pool.as_ref() else { return Ok(()) };
            let frame = pool.TryGetNextFrame()?;
            let content = frame.ContentSize()?;
            if content.Width <= 0 || content.Height <= 0 {
                return Ok(()); // minimised: keep the last frame
            }
            let (w, h) = (content.Width as u32, content.Height as u32);
            let mut l = shared.lock().unwrap();
            // The pool always has the same size as `latest`.
            if (w, h) != (l.width, l.height) {
                // Window resized: resize the pool and replace the target texture; the
                // next frame arrives at the new size.
                // WinRT device handles are not Send, so rebuild one from the context (rare path).
                let device = unsafe { ctx.GetDevice()? };
                let d3d: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)? }.cast()?;
                pool.Recreate(&d3d, format, 2, SizeInt32 { Width: content.Width, Height: content.Height })?;
                *l = Latest { texture: create_texture(&device, w, h)?, width: w, height: h, generation: next_generation() };
                return Ok(());
            }
            let src: ID3D11Texture2D = unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src.GetDesc(&mut desc) };
            if desc.Width == l.width && desc.Height == l.height {
                unsafe { ctx.CopyResource(&l.texture, &src) };
                counter.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(Self { latest, frames_captured, closed, session, pool, _item: item })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads back a texture whose width is not a multiple of the GPU's row alignment.
    #[test]
    #[ignore = "needs a GPU"]
    fn read_back_packs_rows() {
        let gpu = Gpu::new().unwrap();
        let (w, h) = (1366, 77);
        let texture = create_texture(&gpu.device, w, h).unwrap();
        let rtv = unsafe {
            let mut v = None;
            gpu.device.CreateRenderTargetView(&texture, None, Some(&mut v)).unwrap();
            v.unwrap()
        };
        unsafe { gpu.context.ClearRenderTargetView(&rtv, &[1.0, 0.5, 0.0, 1.0]) }; // RGBA orange
        let latest = Mutex::new(Latest { texture, width: w, height: h, generation: 0 });
        let (rw, rh, data) = read_back(&gpu, &latest).unwrap();
        assert_eq!((rw, rh, data.len()), (w, h, (w * h * 4) as usize));
        assert!(data.chunks_exact(4).all(|p| p[0] == 0 && (127..=128).contains(&p[1]) && p[2] == 255), "BGRA orange everywhere");
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
