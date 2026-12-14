//! TOC: Capture (DXGI duplication of the primary output) · poll (visual change
//! detection) · gpu_frame/pixels (retained picture for encoding and keepalives) ·
//! reopen (recover after access loss on the same device) · cursor compositing.
use protocol::desktop::{Cursor, Display};
use windows::{
    core::{Interface, Result},
    Win32::{
        Foundation::{E_ACCESSDENIED, HMODULE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
    },
};

pub struct Capture {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    surface: Option<ID3D11Texture2D>,
    last: Vec<u8>,
    composed: Vec<u8>,
    stale: bool,
    rotation: DXGI_MODE_ROTATION,
    pointer: Vec<u8>,
    shape: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    pointer_x: i32,
    pointer_y: i32,
    pointer_visible: bool,
    /// Embedded also covers drivers that paint the cursor in the desktop
    /// texture. Only a separate DXGI pointer can be removed from the stream.
    pub cursor: Cursor,
    shape_changed: bool,
    pub display: Display,
}
impl Capture {
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut found = None;
            for ai in 0..32 {
                let Ok(adapter) = factory.EnumAdapters1(ai) else {
                    break;
                };
                for oi in 0..32 {
                    let Ok(output) = adapter.EnumOutputs(oi) else {
                        break;
                    };
                    let desc = output.GetDesc()?;
                    if desc.AttachedToDesktop.as_bool()
                        && desc.DesktopCoordinates.left == 0
                        && desc.DesktopCoordinates.top == 0
                    {
                        found = Some((adapter.clone(), output, desc));
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            let (adapter, output, desc) = found.ok_or_else(|| {
                windows::core::Error::new(DXGI_ERROR_NOT_FOUND, "No active primary display")
            })?;
            let mut device = None;
            let mut context = None;
            let create = |flags,
                          device: &mut Option<ID3D11Device>,
                          context: &mut Option<ID3D11DeviceContext>| {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(device),
                    None,
                    Some(context),
                )
            };
            create(
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                &mut device,
                &mut context,
            )
            .or_else(|_| create(D3D11_CREATE_DEVICE_BGRA_SUPPORT, &mut device, &mut context))?;
            let device = device.unwrap();
            let context = context.unwrap();
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let output = output.cast::<IDXGIOutput1>()?;
            let duplication = output.DuplicateOutput(&device)?;
            let r = desc.DesktopCoordinates;
            let width = (r.right - r.left) as u32;
            let height = (r.bottom - r.top) as u32;
            Ok(Self {
                device,
                context,
                output,
                duplication: Some(duplication),
                staging: None,
                surface: None,
                last: vec![],
                composed: vec![],
                stale: false,
                rotation: desc.Rotation,
                pointer: vec![],
                shape: Default::default(),
                pointer_x: 0,
                pointer_y: 0,
                pointer_visible: false,
                cursor: Cursor::Embedded,
                shape_changed: false,
                display: Display {
                    width,
                    height,
                    left: r.left,
                    top: r.top,
                    source_width: width,
                    source_height: height,
                },
            })
        }
    }
    /// True when the picture or the pointer changed. An owned GPU copy is kept
    /// before ReleaseFrame, so the last picture stays encodable for keepalives
    /// even while duplication is lost (UAC, lock screen, full-screen switches).
    pub fn poll(&mut self) -> Result<bool> {
        let result = self.acquire();
        if result.is_err() {
            self.duplication = None;
        }
        result
    }
    /// A mode switch must repaint even on a static desktop, so the remote
    /// cursor disappears from the last picture (or returns on ReleaseAll).
    pub fn update_cursor(&mut self, local: bool) -> bool {
        let before = self.cursor;
        if !local || !self.pointer_visible {
            self.cursor = Cursor::Embedded;
        } else if self.shape_changed || before == Cursor::Embedded {
            self.cursor = system_cursor();
        }
        self.shape_changed = false;
        before != self.cursor
    }
    fn acquire(&mut self) -> Result<bool> {
        let Some(duplication) = self.duplication.clone() else {
            return Err(windows::core::Error::new(
                DXGI_ERROR_ACCESS_LOST,
                "Desktop duplication lost",
            ));
        };
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match duplication.AcquireNextFrame(0, &mut info, &mut resource) {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            let result = (|| -> Result<bool> {
                let mut changed = false;
                if info.LastMouseUpdateTime != 0 {
                    self.pointer_x = info.PointerPosition.Position.x;
                    self.pointer_y = info.PointerPosition.Position.y;
                    self.pointer_visible = info.PointerPosition.Visible.as_bool();
                    changed = true;
                }
                if info.PointerShapeBufferSize > 0 && info.PointerShapeBufferSize <= 4 * 1024 * 1024
                {
                    self.pointer.resize(info.PointerShapeBufferSize as usize, 0);
                    let mut size = 0;
                    duplication.GetFramePointerShape(
                        info.PointerShapeBufferSize,
                        self.pointer.as_mut_ptr().cast(),
                        &mut size,
                        &mut self.shape,
                    )?;
                    self.pointer.truncate(size as usize);
                    self.shape_changed = true;
                    changed = true;
                }
                // Mouse-only updates do not require another desktop texture copy.
                if info.LastPresentTime == 0 && self.surface.is_some() {
                    // Moving the native Mac pointer needs no new H.264 frame.
                    // update_cursor handles any change of visibility or shape.
                    return Ok(changed && self.cursor == Cursor::Embedded);
                }
                let texture: ID3D11Texture2D = resource
                    .as_ref()
                    .ok_or_else(|| {
                        windows::core::Error::new(
                            DXGI_ERROR_ACCESS_LOST,
                            "Desktop texture unavailable",
                        )
                    })?
                    .cast()?;
                if self.surface.is_none() {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    desc.Usage = D3D11_USAGE_DEFAULT;
                    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                    desc.CPUAccessFlags = 0;
                    desc.MiscFlags = 0;
                    self.device
                        .CreateTexture2D(&desc, None, Some(&mut self.surface))?;
                }
                self.context
                    .CopyResource(self.surface.as_ref().unwrap(), &texture);
                self.stale = true;
                Ok(true)
            })();
            let released = duplication.ReleaseFrame();
            let changed = result?;
            released?;
            Ok(changed)
        }
    }
    /// Ok(false) while the desktop is still unavailable (secure desktop, lock
    /// screen). Err when only a full rebuild can help: new geometry or a lost device.
    pub fn reopen(&mut self) -> Result<bool> {
        unsafe {
            self.duplication = None;
            self.device.GetDeviceRemovedReason()?;
            let desc = self.output.GetDesc()?;
            let r = desc.DesktopCoordinates;
            if !desc.AttachedToDesktop.as_bool()
                || r.left != self.display.left
                || r.top != self.display.top
                || (r.right - r.left) as u32 != self.display.source_width
                || (r.bottom - r.top) as u32 != self.display.source_height
                || desc.Rotation != self.rotation
            {
                return Err(windows::core::Error::new(
                    DXGI_ERROR_ACCESS_LOST,
                    "Display geometry changed",
                ));
            }
            match self.output.DuplicateOutput(&self.device) {
                Ok(d) => {
                    self.duplication = Some(d);
                    Ok(true)
                }
                Err(e)
                    if [
                        E_ACCESSDENIED,
                        DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
                        DXGI_ERROR_SESSION_DISCONNECTED,
                        DXGI_ERROR_UNSUPPORTED,
                    ]
                    .contains(&e.code()) =>
                {
                    Ok(false)
                }
                Err(e) => Err(e),
            }
        }
    }
    pub fn gpu_frame(&self) -> Option<super::gpu::Frame<'_>> {
        self.surface.as_ref().map(|texture| super::gpu::Frame {
            texture,
            rotation: self.rotation,
            width: self.display.width,
            height: self.display.height,
            pointer: &self.pointer,
            shape: &self.shape,
            pointer_x: self.pointer_x,
            pointer_y: self.pointer_y,
            pointer_visible: self.pointer_visible && self.cursor == Cursor::Embedded,
        })
    }
    /// Compatibility fallback: oriented BGRA with the cursor composited. Reads the
    /// GPU copy back only when the desktop changed; buffers are reused.
    pub fn pixels(&mut self) -> Result<Option<&[u8]>> {
        if self.stale || self.last.is_empty() {
            let Some(texture) = self.surface.clone() else {
                return Ok(None);
            };
            self.read_back(&texture)?;
            self.stale = false;
        }
        let mut composed = std::mem::take(&mut self.composed);
        composed.clear();
        composed.extend_from_slice(&self.last);
        self.composite_cursor(&mut composed);
        self.composed = composed;
        Ok(Some(&self.composed))
    }
    fn read_back(&mut self, texture: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if self.staging.is_none() {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut self.staging))?;
            }
            let staging = self.staging.as_ref().unwrap();
            self.context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let w = self.display.width as usize;
            let h = self.display.height as usize;
            self.last.resize(w * h * 4, 0);
            let pixels = std::slice::from_raw_parts(
                mapped.pData as *const u8,
                mapped.RowPitch as usize * desc.Height as usize,
            );
            for y in 0..h {
                // Normal displays use a row copy, not millions of tiny copies.
                if matches!(
                    self.rotation,
                    DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
                ) {
                    let src = y * mapped.RowPitch as usize;
                    self.last[y * w * 4..(y + 1) * w * 4]
                        .copy_from_slice(&pixels[src..src + w * 4]);
                    continue;
                }
                for x in 0..w {
                    let (sx, sy) = match self.rotation {
                        DXGI_MODE_ROTATION_ROTATE90 => (y, desc.Height as usize - 1 - x),
                        DXGI_MODE_ROTATION_ROTATE180 => {
                            (desc.Width as usize - 1 - x, desc.Height as usize - 1 - y)
                        }
                        DXGI_MODE_ROTATION_ROTATE270 => (desc.Width as usize - 1 - y, x),
                        _ => (x, y),
                    };
                    let src = sy * mapped.RowPitch as usize + sx * 4;
                    let dst = (y * w + x) * 4;
                    self.last[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
            self.context.Unmap(staging, 0);
            Ok(())
        }
    }
    fn composite_cursor(&self, pixels: &mut [u8]) {
        if self.cursor != Cursor::Embedded || !self.pointer_visible || self.pointer.is_empty() {
            return;
        }
        let sw = self.shape.Width as usize;
        let sh = if self.shape.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
            self.shape.Height as usize / 2
        } else {
            self.shape.Height as usize
        };
        let pitch = self.shape.Pitch as usize;
        let w = self.display.width as usize;
        let h = self.display.height as usize;
        for y in 0..sh {
            for x in 0..sw {
                let px = self.pointer_x + x as i32;
                let py = self.pointer_y + y as i32;
                if px < 0 || py < 0 || px as usize >= w || py as usize >= h {
                    continue;
                }
                let dst = (py as usize * w + px as usize) * 4;
                if self.shape.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
                    let a = y * pitch + x / 8;
                    let b = (y + sh) * pitch + x / 8;
                    if b >= self.pointer.len() {
                        continue;
                    }
                    let mask = 0x80 >> (x % 8);
                    let and = if self.pointer[a] & mask != 0 { 255 } else { 0 };
                    let xor = if self.pointer[b] & mask != 0 { 255 } else { 0 };
                    for c in 0..3 {
                        pixels[dst + c] = (pixels[dst + c] & and) ^ xor;
                    }
                } else {
                    let src = y * pitch + x * 4;
                    if src + 4 > self.pointer.len() {
                        continue;
                    }
                    let alpha = self.pointer[src + 3] as u32;
                    for c in 0..3 {
                        pixels[dst + c] = if self.shape.Type
                            == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
                        {
                            if alpha != 0 {
                                pixels[dst + c] ^ self.pointer[src + c]
                            } else {
                                self.pointer[src + c]
                            }
                        } else {
                            ((self.pointer[src + c] as u32 * alpha
                                + pixels[dst + c] as u32 * (255 - alpha))
                                / 255) as u8
                        };
                    }
                }
            }
        }
    }
}

/// Map shared Windows system handles only. Custom drawing tools, busy
/// indicators and other shapes keep their original pixels in the video.
fn system_cursor() -> Cursor {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, IDC_ARROW, IDC_CROSS, IDC_HAND,
        IDC_IBEAM, IDC_SIZENS, IDC_SIZEWE,
    };
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetCursorInfo(&mut info).is_err() || info.flags != CURSOR_SHOWING {
            return Cursor::Embedded;
        }
        for (id, cursor) in [
            (IDC_ARROW, Cursor::Arrow),
            (IDC_IBEAM, Cursor::Text),
            (IDC_HAND, Cursor::Hand),
            (IDC_CROSS, Cursor::Crosshair),
            (IDC_SIZEWE, Cursor::Horizontal),
            (IDC_SIZENS, Cursor::Vertical),
        ] {
            if LoadCursorW(None, id).is_ok_and(|handle| handle == info.hCursor) {
                return cursor;
            }
        }
    }
    Cursor::Embedded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs an interactive Windows desktop"]
    fn desktop_pointer_switches_without_modifying_the_physical_cursor() {
        let _desktop = super::super::probe::exclusive();
        let mut capture = Capture::new().unwrap();
        for _ in 0..60 {
            capture.poll().unwrap();
            if capture.surface.is_some() && capture.pointer_visible {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        let separate = capture.pointer_visible;
        let system = system_cursor();
        eprintln!("DXGI separate cursor: {separate}, Windows cursor: {system:?}");
        assert!(!capture.update_cursor(false));
        assert_eq!(capture.gpu_frame().unwrap().pointer_visible, separate);
        let switched = capture.update_cursor(true);
        assert_eq!(switched, separate && system != Cursor::Embedded);
        assert_eq!(capture.gpu_frame().unwrap().pointer_visible, separate && !switched);
        assert_eq!(capture.update_cursor(false), switched);
        assert_eq!(capture.gpu_frame().unwrap().pointer_visible, separate);
    }
}
