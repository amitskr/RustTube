use crate::{DevicePixels, Size, size};
use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::{S_OK, WAIT_TIMEOUT},
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIKeyedMutex},
        },
    },
    core::Interface,
};

/// An immutable picture in a shared BGRA texture. Keep the Arc alive for as
/// long as a scene, including a cached or replayed scene, can sample it.
#[derive(Debug)]
pub struct D3D11Image {
    /// Dimensions in device pixels.
    pub size: Size<DevicePixels>,
    /// Device that opened the shared resource.
    pub device: ID3D11Device,
    /// Shader resource view on the compositor's device.
    pub view: ID3D11ShaderResourceView,
    /// Synchronizes the producer and consumer devices.
    pub mutex: IDXGIKeyedMutex,
}

impl D3D11Image {
    /// Wrap a single-plane, keyed-mutex BGRA texture opened on the compositor.
    pub fn new(texture: &ID3D11Texture2D) -> Result<Self> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            ensure!(
                desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                    && desc.ArraySize == 1
                    && desc.MipLevels == 1
                    && desc.SampleDesc.Count == 1,
                "Invalid shared image texture"
            );
            let device = texture.GetDevice()?;
            let mut view = None;
            device.CreateShaderResourceView(texture, None, Some(&mut view))?;
            Ok(Self {
                size: size(desc.Width.into(), desc.Height.into()),
                device,
                view: view.context("Missing shader resource view")?,
                mutex: texture.cast()?,
            })
        }
    }
}

/// A scoped acquisition of key 0. Both devices use the same key because the
/// producer only reuses textures with no outstanding picture references.
pub struct D3D11TextureGuard<'a>(&'a IDXGIKeyedMutex);

impl<'a> D3D11TextureGuard<'a> {
    /// A finite timeout prevents a stalled GPU from hanging the UI.
    pub fn acquire(mutex: &'a IDXGIKeyedMutex, timeout_ms: u32) -> Result<Option<Self>> {
        // AcquireSync can return WAIT_TIMEOUT or WAIT_ABANDONED as positive
        // HRESULTs. The generated windows-rs Result<()> would lose that status.
        let result = unsafe {
            (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), 0, timeout_ms)
        };
        if result == S_OK {
            Ok(Some(Self(mutex)))
        } else if result.0 == WAIT_TIMEOUT.0 as i32 {
            Ok(None)
        } else {
            anyhow::bail!("Shared texture acquisition failed: {result:?}");
        }
    }
}

impl Drop for D3D11TextureGuard<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.ReleaseSync(0) };
    }
}
