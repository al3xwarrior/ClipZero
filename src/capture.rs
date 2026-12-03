//! Windows Graphics Capture (WGC) of a monitor into a GPU texture.
//!
//! Each captured frame is copied GPU-to-GPU into `latest`; nothing is read back
//! to the CPU. The encoder samples `latest` at its own fixed frame rate.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{HMODULE, POINT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice},
            Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
    core::{Interface, Result},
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

pub struct MonitorCapture {
    pub width: u32,
    pub height: u32,
    /// Most recent captured frame (BGRA). Read by the encoder's video processor.
    pub latest: ID3D11Texture2D,
    pub frames_captured: Arc<AtomicU64>,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
}

impl MonitorCapture {
    /// Starts capturing the primary monitor.
    /// shortcut: primary monitor only and its size is assumed fixed while recording; window/game capture with resize handling comes with game detection (milestone 4).
    pub fn start(gpu: &Gpu, fps: u32) -> Result<Self> {
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor)? };
        let size = item.Size()?;
        let (width, height) = (size.Width as u32, size.Height as u32);

        let latest = unsafe {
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
            gpu.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
            tex.unwrap()
        };

        let d3d: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&gpu.device.cast::<IDXGIDevice>()?)? }.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        // Not available on every Windows 10 build; recording still works without them.
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetMinUpdateInterval(TimeSpan { duration: 10_000_000 / fps.max(1) as i64 });

        let frames_captured = Arc::new(AtomicU64::new(0));
        let (ctx, dst, counter) = (gpu.context.clone(), latest.clone(), frames_captured.clone());
        pool.FrameArrived(&TypedEventHandler::new(move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
            let Some(pool) = pool.as_ref() else { return Ok(()) };
            let frame = pool.TryGetNextFrame()?;
            let src: ID3D11Texture2D = unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
            unsafe { ctx.CopyResource(&dst, &src) };
            counter.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }))?;
        session.StartCapture()?;
        Ok(Self { width, height, latest, frames_captured, session, pool })
    }
}

impl Drop for MonitorCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
