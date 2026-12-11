//! Windows.Graphics.Capture (WGC) backend for window screenshots.
//!
//! Used when PrintWindow returns black (UWP / DirectComposition) AND/OR
//! when the target window is occluded by another window. WGC captures
//! the window's own composited frames out of DWM regardless of z-order,
//! which is the only correct way to screenshot UWP apps like Calculator
//! when they're behind the user's terminal.
//!
//! Constraints:
//! - Minimum OS: Windows 10 version 1903 (~April 2019). ~100% of users
//!   today; we surface a structured error on older builds.
//! - Cannot capture **minimized** windows. They have no rendered content.
//!   `get_window_state` still returns the UIA tree for a minimized target
//!   (the screenshot is reported unavailable). We surface this as an
//!   error with the recommended fallback.
//! - The D3D11 device + WinRT `IDirect3DDevice` wrapper are cached across
//!   captures (and invalidated automatically on device-removed / TDR) to avoid
//!   paying ~50 ms of device creation per screenshot.

use anyhow::{bail, Context, Result};
use std::sync::Mutex;
use std::time::Duration;

use windows::{
    core::Interface,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
                D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            },
            Dxgi::IDXGIDevice,
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
        UI::WindowsAndMessaging::{GetWindowRect, IsIconic},
    },
};

struct CachedD3d {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    direct3d_device: IDirect3DDevice,
}

// SAFETY: `CachedD3d` is only accessed while holding `WGC_D3D`, which
// serializes all immediate `ID3D11DeviceContext` calls. `ID3D11Device` and
// WinRT `IDirect3DDevice` are free-threaded.
unsafe impl Send for CachedD3d {}

static WGC_D3D: Mutex<Option<CachedD3d>> = Mutex::new(None);

unsafe fn create_d3d_bundle() -> Result<CachedD3d> {
    let mut d3d_device: Option<ID3D11Device> = None;
    let mut d3d_context: Option<ID3D11DeviceContext> = None;
    let mut create = |driver_type| {
        D3D11CreateDevice(
            None,
            driver_type,
            windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut d3d_device),
            None,
            Some(&mut d3d_context),
        )
    };
    if create(D3D_DRIVER_TYPE_HARDWARE).is_err() {
        create(D3D_DRIVER_TYPE_WARP)
            .context("D3D11CreateDevice failed (hardware and WARP feature-level 11.0 + BGRA)")?;
    }
    let device = d3d_device.context("D3D11CreateDevice returned a None device")?;
    let context = d3d_context.context("D3D11CreateDevice returned a None context")?;
    let dxgi_device: IDXGIDevice = device
        .cast()
        .context("ID3D11Device → IDXGIDevice cast")?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
        .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
    let direct3d_device: IDirect3DDevice = inspectable
        .cast()
        .context("CreateDirect3D11DeviceFromDXGIDevice → IDirect3DDevice cast")?;
    Ok(CachedD3d {
        device,
        context,
        direct3d_device,
    })
}

unsafe fn get_or_init_d3d() -> Result<(ID3D11Device, IDirect3DDevice)> {
    let mut guard = WGC_D3D.lock().unwrap_or_else(|e| e.into_inner());
    let healthy = guard
        .as_ref()
        .is_some_and(|cached| cached.device.GetDeviceRemovedReason().is_ok());
    if !healthy {
        *guard = Some(create_d3d_bundle()?);
    }
    let cached = guard.as_ref().expect("just initialized");
    Ok((cached.device.clone(), cached.direct3d_device.clone()))
}

/// Compute `(off_x, off_y, crop_w, crop_h)` inside a WGC texture of size
/// `raw_w × raw_h` so the output aligns with `DWMWA_EXTENDED_FRAME_BOUNDS` +
/// `inset` (matching `bitmap_to_screen` and the PrintWindow / screen-region
/// capture paths).
///
/// WGC frames for top-level HWNDs normally include the invisible DWM drop-shadow
/// border (`GetWindowRect` dimensions), though some DWM configurations size the
/// frame to `DWMWA_EXTENDED_FRAME_BOUNDS` directly. Both layouts are handled so
/// pixel `(0, 0)` always maps to `(dwm.left + inset, dwm.top + inset)`.
fn compute_wgc_dwm_crop(
    raw_w: i32,
    raw_h: i32,
    win_rect: Option<RECT>,
    dwm_rect: Option<RECT>,
    inset: i32,
) -> (usize, usize, usize, usize) {
    if raw_w <= 0 || raw_h <= 0 {
        return (0, 0, 0, 0);
    }
    let fallback = (0usize, 0usize, raw_w as usize, raw_h as usize);
    let Some(dwm) = dwm_rect else {
        return fallback;
    };
    let dwm_w = dwm.right - dwm.left;
    let dwm_h = dwm.bottom - dwm.top;
    let crop_w = dwm_w - 2 * inset;
    let crop_h = dwm_h - 2 * inset;
    if crop_w <= 0 || crop_h <= 0 {
        return fallback;
    }

    // Case A: WGC frame includes the GetWindowRect shadow border (the common
    // Win10/11 case). Apply the exact (dwm - win_rect) offset + inset.
    if let Some(win) = win_rect {
        let win_w = win.right - win.left;
        let win_h = win.bottom - win.top;
        if raw_w == win_w && raw_h == win_h {
            let off_x = (dwm.left - win.left) + inset;
            let off_y = (dwm.top - win.top) + inset;
            if off_x >= 0
                && off_y >= 0
                && off_x + crop_w <= raw_w
                && off_y + crop_h <= raw_h
            {
                return (off_x as usize, off_y as usize, crop_w as usize, crop_h as usize);
            }
        }
    }

    // Case B: WGC frame is already sized to DWMWA_EXTENDED_FRAME_BOUNDS.
    // Apply only the 1-px inset so pixel (0, 0) stays aligned with
    // `bitmap_to_screen`.
    if raw_w == dwm_w && raw_h == dwm_h && inset >= 0 && 2 * inset < raw_w && 2 * inset < raw_h {
        return (inset as usize, inset as usize, crop_w as usize, crop_h as usize);
    }

    // Case C: minor rounding difference between GetWindowRect and WGC texture
    // size while still larger than the DWM rect — use the (dwm - win_rect)
    // origin if it fits cleanly inside the texture.
    if let Some(win) = win_rect {
        let off_x = (dwm.left - win.left) + inset;
        let off_y = (dwm.top - win.top) + inset;
        if off_x >= 0
            && off_y >= 0
            && off_x + crop_w <= raw_w
            && off_y + crop_h <= raw_h
        {
            return (off_x as usize, off_y as usize, crop_w as usize, crop_h as usize);
        }
    }

    fallback
}

/// Capture a window via WGC, returning BGRA pixels + (width, height).
/// Caller is responsible for encoding to PNG (or whatever format) via
/// `cua_driver_core::image_utils::encode_bgra_to_png`.
pub fn screenshot_window_via_wgc(hwnd: u64) -> Result<(Vec<u8>, u32, u32)> {
    unsafe { wgc_capture_impl(HWND(hwnd as *mut _)) }
}

unsafe fn wgc_capture_impl(hwnd: HWND) -> Result<(Vec<u8>, u32, u32)> {
    if IsIconic(hwnd).as_bool() {
        bail!(
            "WGC cannot capture a minimized window (no rendered content). \
             Call bring_to_front with this window_id to restore it first. \
             `get_window_state` still returns the \
             UIA tree for a minimized window (the screenshot is reported \
             unavailable)."
        );
    }

    // 1. Obtain (or lazily create) the cached D3D11 + WinRT device bundle.
    let (d3d_device, direct3d_device) = get_or_init_d3d()?;

    // 2. GraphicsCaptureItem for our target HWND.
    let interop_factory: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("IGraphicsCaptureItemInterop activation factory")?;
    let item: GraphicsCaptureItem = interop_factory.CreateForWindow(hwnd).context(
        "IGraphicsCaptureItemInterop::CreateForWindow failed — \
             requires Win10 1903+ and the target window must exist",
    )?;
    let item_size = item.Size().context("GraphicsCaptureItem::Size")?;
    if item_size.Width <= 0 || item_size.Height <= 0 {
        bail!(
            "WGC item size is {}x{} — target may be hidden/cloaked. \
             Try restoring the window or use UIA.",
            item_size.Width,
            item_size.Height
        );
    }

    // 3. Frame pool + capture session.
    //    `CreateFreeThreaded` (not `Create`) — `Create` requires the
    //    calling thread to have a CoreDispatcher/event loop running
    //    for FrameArrived to fire, which we don't have inside a
    //    daemon's spawn_blocking thread.
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        item_size,
    )
    .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?;
    let session = pool
        .CreateCaptureSession(&item)
        .context("Direct3D11CaptureFramePool::CreateCaptureSession")?;

    // 4. Hide the WGC capture indicator (yellow border) if the build
    //    supports it. Available since Win11 (IsBorderRequired property).
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);

    // 5. Start capture, then poll TryGetNextFrame until a frame arrives or we
    //    time out.
    session
        .StartCapture()
        .context("GraphicsCaptureSession::StartCapture")?;

    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    let mut frame_opt = None;
    while std::time::Instant::now() < deadline {
        match pool.TryGetNextFrame() {
            Ok(f) => {
                frame_opt = Some(f);
                break;
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let frame = frame_opt.ok_or_else(|| {
        anyhow::anyhow!(
            "WGC TryGetNextFrame returned no frame within 1500 ms — \
         DWM may not be compositing this window (cloaked / not actually \
         rendered). Fall through to screen-region BitBlt."
        )
    })?;

    // 6. Pull the underlying ID3D11Texture2D out of the WinRT frame surface.
    let surface = frame.Surface().context("frame.Surface")?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("IDirect3DSurface → IDirect3DDxgiInterfaceAccess cast")?;
    let frame_texture: ID3D11Texture2D = access
        .GetInterface()
        .context("IDirect3DDxgiInterfaceAccess::GetInterface(ID3D11Texture2D)")?;

    // 7. Create a staging texture we can map for CPU read.
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    frame_texture.GetDesc(&mut desc);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    d3d_device
        .CreateTexture2D(&desc, None, Some(&mut staging))
        .context("CreateTexture2D(staging)")?;
    let staging = staging.context("CreateTexture2D returned a None texture")?;

    // 8. Query window & DWM extended frame bounds so we crop out the invisible
    //    DWM drop-shadow margin (aligning with `bitmap_to_screen`).
    let mut wr = RECT::default();
    let win_rect = GetWindowRect(hwnd, &mut wr).ok().map(|_| wr);
    let dwm_rect = crate::capture::dwm_extended_frame_bounds(hwnd);
    let (off_x, off_y, out_w, out_h) = compute_wgc_dwm_crop(
        desc.Width as i32,
        desc.Height as i32,
        win_rect,
        dwm_rect,
        crate::capture::DWM_CROP_INSET_PX,
    );

    // 9. Serialize immediate-context CopyResource + Map + row-copy under the
    //    device mutex. Invalidate the cached device if Map fails (e.g. TDR).
    let bgra = {
        let mut guard = WGC_D3D.lock().unwrap_or_else(|e| e.into_inner());
        let d3d_context = guard
            .as_ref()
            .context("cached D3D11 context vanished during WGC readback")?
            .context
            .clone();
        d3d_context.CopyResource(&staging, &frame_texture);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if let Err(err) = d3d_context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) {
            *guard = None;
            return Err(err).context("ID3D11DeviceContext::Map");
        }
        let stride = mapped.RowPitch as usize;
        let row_bytes = out_w * 4;
        let mut bgra = vec![0u8; row_bytes * out_h];
        let src_base = mapped.pData as *const u8;
        for row in 0..out_h {
            std::ptr::copy_nonoverlapping(
                src_base.add((off_y + row) * stride + off_x * 4),
                bgra.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        d3d_context.Unmap(&staging, 0);
        bgra
    };

    // 10. Cleanup: close the session and pool explicitly.
    let _ = session.Close();
    let _ = pool.Close();

    Ok((bgra, out_w as u32, out_h as u32))
}

#[cfg(test)]
mod wgc_crop_tests {
    use super::compute_wgc_dwm_crop;
    use windows::Win32::Foundation::RECT;

    #[test]
    fn crops_invisible_dwm_shadow_when_wgc_matches_window_rect() {
        let win = RECT {
            left: 100,
            top: 100,
            right: 914,
            bottom: 707,
        };
        let dwm = RECT {
            left: 107,
            top: 100,
            right: 907,
            bottom: 700,
        };
        // WGC captured 814x607 (with 7px left/right/bottom shadow).
        assert_eq!(
            compute_wgc_dwm_crop(814, 607, Some(win), Some(dwm), 1),
            (8, 1, 798, 598)
        );
    }

    #[test]
    fn applies_inset_only_when_wgc_already_matches_dwm_bounds() {
        let win = RECT {
            left: 100,
            top: 100,
            right: 914,
            bottom: 707,
        };
        let dwm = RECT {
            left: 107,
            top: 100,
            right: 907,
            bottom: 700,
        };
        // WGC captured 800x600 (DWM frame bounds directly).
        assert_eq!(
            compute_wgc_dwm_crop(800, 600, Some(win), Some(dwm), 1),
            (1, 1, 798, 598)
        );
    }

    #[test]
    fn keeps_full_frame_when_dwm_bounds_unavailable() {
        assert_eq!(
            compute_wgc_dwm_crop(800, 600, None, None, 1),
            (0, 0, 800, 600)
        );
    }
}
