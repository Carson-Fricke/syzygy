//! Presents one tab's frames in its child window.
//!
//! CEF owns an accelerated frame until its callback returns. Copy on the GPU
//! to a flip chain we own. During live resize DXGI stretches the previous
//! frame until Chromium produces a frame at the new size.
use windows::{
    Win32::{
        Foundation::{HANDLE, HMODULE, HWND},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
    },
    core::Interface,
};

/// One frame from CEF: a shared texture, or pixels with their size.
pub(crate) enum Paint {
    Shared(HANDLE),
    Pixels(*const u8, u32, u32),
}

#[derive(Default)]
pub(crate) struct Surface {
    device: Option<ID3D11Device1>,
    context: Option<ID3D11DeviceContext>,
    chain: Option<IDXGISwapChain1>,
    frame: Option<ID3D11Texture2D>,
    popup: Option<ID3D11Texture2D>,
    size: (u32, u32),
    /// Where the popup widget sits in the frame, in pixels.
    origin: (i32, i32),
    window: HWND,
}

fn size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a valid out parameter for a live texture.
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

impl Surface {
    /// A device for `window`: hardware, or the software rasterizer.
    pub fn new(window: HWND) -> Option<Self> {
        let (mut device, mut context) = (None, None);
        [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP]
            .into_iter()
            .find(|driver| {
                // SAFETY: both out parameters outlive the call.
                unsafe {
                    D3D11CreateDevice(
                        None,
                        *driver,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                }
                .is_ok()
            })?;
        Some(Self {
            device: Some(device?.cast().ok()?),
            context,
            window,
            ..Default::default()
        })
    }

    /// Take a frame of the page, or of its popup widget, and present it.
    /// False when the frame could not be shown.
    pub fn update(&mut self, popup: bool, frame: Paint) -> bool {
        self.copy(popup, frame).is_some()
    }

    fn copy(&mut self, popup: bool, frame: Paint) -> Option<()> {
        let (device, context) = (self.device.clone()?, self.context.clone()?);
        let (source, width, height) = match frame {
            Paint::Shared(handle) => {
                // SAFETY: CEF keeps the shared texture alive for this callback.
                let texture: ID3D11Texture2D =
                    unsafe { device.OpenSharedResource1(handle) }.ok()?;
                let (width, height) = size(&texture);
                (Ok(texture), width, height)
            }
            Paint::Pixels(pixels, width, height) => (Err(pixels), width, height),
        };
        if width == 0 || height == 0 {
            return None;
        }
        let slot = if popup {
            &mut self.popup
        } else {
            &mut self.frame
        };
        if slot.as_ref().map(size) != Some((width, height)) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            *slot = None;
            // SAFETY: `desc` describes a plain BGRA texture and `slot` receives it.
            unsafe { device.CreateTexture2D(&desc, None, Some(slot)) }.ok()?;
        }
        let target = slot.clone()?;
        match source {
            // SAFETY: both textures belong to `device` and have the same size and format.
            Ok(texture) => unsafe { context.CopyResource(&target, &texture) },
            Err(pixels) if pixels.is_null() => return None,
            // SAFETY: CEF passes `width * height` BGRA pixels, valid for this callback.
            Err(pixels) => unsafe {
                context.UpdateSubresource(&target, 0, None, pixels.cast(), width * 4, 0)
            },
        }
        if !popup {
            self.resize(&device, width, height)?;
        }
        self.present();
        Some(())
    }

    fn resize(&mut self, device: &ID3D11Device1, width: u32, height: u32) -> Option<()> {
        if let Some(chain) = &self.chain {
            if self.size != (width, height) {
                // SAFETY: no back buffer reference outlives `present`.
                unsafe {
                    chain.ResizeBuffers(
                        0,
                        width,
                        height,
                        DXGI_FORMAT_UNKNOWN,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                }
                .ok()?;
            }
        } else {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                ..Default::default()
            };
            // SAFETY: the device and window are live and `desc` is a valid flip chain.
            unsafe {
                let factory: IDXGIFactory2 = device
                    .cast::<IDXGIDevice>()
                    .ok()?
                    .GetAdapter()
                    .ok()?
                    .GetParent()
                    .ok()?;
                self.chain = Some(
                    factory
                        .CreateSwapChainForHwnd(device, self.window, &desc, None, None)
                        .ok()?,
                );
                let _ = factory.MakeWindowAssociation(self.window, DXGI_MWA_NO_ALT_ENTER);
            }
        }
        self.size = (width, height);
        Some(())
    }

    pub fn place_popup(&mut self, left: i32, top: i32) {
        self.origin = (left, top);
    }

    pub fn clear_popup(&mut self) {
        self.popup = None;
        self.present();
    }

    fn present(&self) {
        let (Some(chain), Some(frame), Some(context)) = (&self.chain, &self.frame, &self.context)
        else {
            return;
        };
        // SAFETY: every resource belongs to this surface's device, and the
        // copied region lies inside both the popup and the back buffer.
        unsafe {
            let Ok(back) = chain.GetBuffer::<ID3D11Texture2D>(0) else {
                return;
            };
            context.CopyResource(&back, frame);
            let (width, height) = self.size;
            if let Some(popup) = &self.popup
                && let (Ok(x), Ok(y)) = (u32::try_from(self.origin.0), u32::try_from(self.origin.1))
                && x < width
                && y < height
            {
                let (popup_width, popup_height) = size(popup);
                let region = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: popup_width.min(width - x),
                    bottom: popup_height.min(height - y),
                    back: 1,
                };
                context.CopySubresourceRegion(&back, 0, x, y, 0, popup, 0, Some(&region));
            }
            let _ = chain.Present(0, DXGI_PRESENT(0));
        }
    }
}
