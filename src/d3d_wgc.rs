use anyhow::{anyhow, Result};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use windows::core::{Interface, HSTRING};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::RoGetActivationFactory;

pub enum CaptureTarget {
    Window(isize),
    Monitor(isize),
}

impl CaptureTarget {
    /// Handle numérico (HWND o HMONITOR) para identificar el objetivo por IPC
    pub fn id(&self) -> isize {
        match self {
            CaptureTarget::Window(h) => *h,
            CaptureTarget::Monitor(m) => *m,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            CaptureTarget::Window(_) => "window",
            CaptureTarget::Monitor(_) => "monitor",
        }
    }
}

#[derive(Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_100ns: i64,
    /// Datos BGRA8 listos para consumir o codificar
    pub bgra: Vec<u8>,
}

pub struct WgcSession {
    pub d3d_device: ID3D11Device,
    pub d3d_context: ID3D11DeviceContext,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    rx: Receiver<Direct3D11CaptureFrame>,
    staging_tex: Option<(u32, u32, ID3D11Texture2D)>,
    /// Último frame visto: permite servir snaps con pantalla quieta (WGC no
    /// emite frame nuevo si el contenido no cambia)
    last: Option<RawFrame>,
}

impl WgcSession {
    pub fn new(target: CaptureTarget) -> Result<Self> {
        let (d3d_device, d3d_context, winrt_device) = create_d3d11_devices()?;
        let item = create_capture_item(&target)?;
        let size = item.Size()?;

        // Pool de 2 buffers en VRAM: latencia minima y cero copias a CPU hasta que se pida
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;

        let session = frame_pool.CreateCaptureSession(&item)?;
        // Desactivar borde amarillo de Windows 11 si el sistema lo permite
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(true);

        let (tx, rx) = mpsc::channel();
        frame_pool.FrameArrived(&TypedEventHandler::new(
            move |pool: &Option<Direct3D11CaptureFramePool>, _| {
                if let Some(pool) = pool {
                    if let Ok(frame) = pool.TryGetNextFrame() {
                        let _ = tx.send(frame);
                    }
                }
                Ok(())
            },
        ))?;

        session.StartCapture()?;

        Ok(Self {
            d3d_device,
            d3d_context,
            frame_pool,
            session,
            rx,
            staging_tex: None,
            last: None,
        })
    }

    /// Obtiene el siguiente frame disponible (drena frames viejos para entregar siempre el mas reciente)
    pub fn next_frame(&mut self, timeout: Duration) -> Result<RawFrame> {
        self.next_frame_opt(timeout)
            .ok_or_else(|| anyhow!("Timeout esperando frame de Windows Graphics Capture"))
    }

    /// Variante sin error: None si no llegó frame nuevo en el timeout
    pub fn next_frame_opt(&mut self, timeout: Duration) -> Option<RawFrame> {
        let mut latest = self.rx.recv_timeout(timeout).ok()?;

        // Descartar cola acumulada para mantener latencia cercana a 0 ms
        while let Ok(newer) = self.rx.try_recv() {
            latest = newer;
        }

        let content_size = latest.ContentSize().ok()?;
        let ts = latest.SystemRelativeTime().map(|t| t.Duration).unwrap_or(0);
        let surface = latest.Surface().ok()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
        let src_tex: ID3D11Texture2D = unsafe { access.GetInterface().ok()? };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut desc) };

        let width = (content_size.Width.max(1) as u32).min(desc.Width);
        let height = (content_size.Height.max(1) as u32).min(desc.Height);

        let bgra = self.copy_texture_to_cpu(&src_tex, width, height, desc.Format).ok()?;

        let frame = RawFrame { width, height, timestamp_100ns: ts, bgra };
        self.last = Some(frame.clone());
        Some(frame)
    }

    /// Frame más reciente posible: uno nuevo si llegó, si no el último
    /// cacheado. El segundo valor indica si fue servido desde caché.
    pub fn latest_frame(&mut self, timeout: Duration) -> Option<(RawFrame, bool)> {
        match self.next_frame_opt(timeout) {
            Some(f) => Some((f, false)),
            None => self.last.clone().map(|f| (f, true)),
        }
    }

    fn copy_texture_to_cpu(
        &mut self,
        src_tex: &ID3D11Texture2D,
        width: u32,
        height: u32,
        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ) -> Result<Vec<u8>> {
        let need_new = match &self.staging_tex {
            Some((w, h, _)) => *w != width || *h != height,
            None => true,
        };

        if need_new {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe {
                self.d3d_device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex))?;
            }
            self.staging_tex = Some((width, height, tex.unwrap()));
        }

        let (_, _, staging) = self.staging_tex.as_ref().unwrap();

        let src_box = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };

        unsafe {
            self.d3d_context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, src_tex, 0, Some(&src_box));

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.d3d_context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

            let row_bytes = (width * 4) as usize;
            let mut out = vec![0u8; row_bytes * height as usize];
            let src_ptr = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;

            for y in 0..height as usize {
                let src_row = std::slice::from_raw_parts(src_ptr.add(y * pitch), row_bytes);
                let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
            }

            self.d3d_context.Unmap(staging, 0);
            Ok(out)
        }
    }
}

impl Drop for WgcSession {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn create_d3d11_devices() -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;

    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }

    let device = device.ok_or_else(|| anyhow!("No se pudo crear ID3D11Device"))?;
    let context = context.ok_or_else(|| anyhow!("No se pudo crear ID3D11DeviceContext"))?;
    let dxgi_device: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
    let winrt_device: IDirect3DDevice = inspectable.cast()?;

    Ok((device, context, winrt_device))
}

fn create_capture_item(target: &CaptureTarget) -> Result<GraphicsCaptureItem> {
    let class_name = HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureItem");
    let interop: IGraphicsCaptureItemInterop = unsafe { RoGetActivationFactory(&class_name)? };

    let item: GraphicsCaptureItem = unsafe {
        match target {
            CaptureTarget::Window(hwnd) => interop.CreateForWindow(HWND(*hwnd as *mut _))?,
            CaptureTarget::Monitor(hmon) => interop.CreateForMonitor(HMONITOR(*hmon as *mut _))?,
        }
    };

    Ok(item)
}
