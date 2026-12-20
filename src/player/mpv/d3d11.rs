use super::*;
use anyhow::{Context, ensure};
use gpui_kit::{D3D11Image, D3D11TextureGuard, RenderImage};
use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
                Fxc::D3DCompile, ID3DInclude,
            },
            Direct3D11::*,
            Dxgi::{
                Common::*, DXGI_ERROR_WAS_STILL_DRAWING, IDXGIDevice, IDXGIKeyedMutex,
                IDXGIResource,
            },
        },
    },
    core::{Interface, PCSTR, s},
};

// Public C ABI in libmpv 0.42's render.h and render_d3d11.h.
const RP_D3D11_INIT_PARAMS: c_int = 21;
const RP_D3D11_FBO: c_int = 22;
const RP_SKIP_RENDERING: c_int = 13;
const MAX_TEXTURES: usize = 8;

#[repr(C)]
struct InitParams {
    device: *mut c_void,
}

#[repr(C)]
struct Fbo {
    tex: *mut c_void,
}

struct TextureSlot {
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    view: ID3D11ShaderResourceView,
    image: Arc<D3D11Image>,
}

struct Sample {
    target: ID3D11Texture2D,
    view: ID3D11UnorderedAccessView,
    staging: ID3D11Texture2D,
    size: (u32, u32),
    pending: bool,
}

pub(super) struct Renderer {
    compositor: ID3D11Device,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    slots: Vec<TextureSlot>,
    sample: Option<Sample>,
    analysis_shader: Option<ID3D11ComputeShader>,
    last_sample: Option<Instant>,
}

impl Renderer {
    pub(super) fn new(compositor: ID3D11Device) -> Result<Self> {
        unsafe {
            // The producer has its own immediate context so libmpv cannot
            // disturb GPUI render state. Both devices use the exact same adapter.
            let adapter = compositor.cast::<IDXGIDevice>()?.GetAdapter()?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let mut renderer = Self {
                compositor,
                device: device.context("Missing D3D11 video device")?,
                context: context.context("Missing D3D11 video context")?,
                slots: Vec::new(),
                sample: None,
                analysis_shader: None,
                last_sample: None,
            };
            // Probe interoperability before changing the player backend.
            renderer.slots.push(renderer.create_slot(640, 360)?);
            Ok(renderer)
        }
    }

    pub(super) unsafe fn create_context(
        &self,
        f: &Fns,
        h: *mut mpv_handle,
    ) -> Result<*mut mpv_render_context> {
        let mut init = InitParams {
            device: self.device.as_raw(),
        };
        let mut params = [
            mpv_render_param {
                kind: RP_API_TYPE,
                data: c"d3d11".as_ptr().cast_mut().cast(),
            },
            mpv_render_param {
                kind: RP_D3D11_INIT_PARAMS,
                data: (&mut init as *mut InitParams).cast(),
            },
            mpv_render_param {
                kind: 0,
                data: std::ptr::null_mut(),
            },
        ];
        let mut rctx = std::ptr::null_mut();
        let rc = unsafe { (f.rc_create)(&mut rctx, h, params.as_mut_ptr()) };
        ensure!(rc >= 0, "D3D11 render context: {}", err_str(rc));
        Ok(rctx)
    }

    fn texture(&self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
            ..Default::default()
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        tex.context("Missing D3D11 texture")
    }

    fn create_slot(&self, w: u32, h: u32) -> Result<TextureSlot> {
        unsafe {
            let texture = self.texture(w, h)?;
            // This legacy DXGI shared handle is scoped to the resource lifetime;
            // it is not an NT handle and must not be closed with CloseHandle.
            let shared = texture.cast::<IDXGIResource>()?.GetSharedHandle()?;
            let mut opened: Option<ID3D11Texture2D> = None;
            self.compositor.OpenSharedResource(shared, &mut opened)?;
            let image = Arc::new(D3D11Image::new(
                &opened.context("Missing shared video texture")?,
            )?);
            let mutex = texture.cast()?;
            let mut view = None;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))?;
            Ok(TextureSlot {
                texture,
                mutex,
                view: view.context("Missing producer texture view")?,
                image,
            })
        }
    }

    /// A slot can only be written once the player and every scene have released
    /// the previous picture. A keyed mutex protects queued GPU work as well.
    fn slot(&mut self, w: u32, h: u32) -> Result<Option<&TextureSlot>> {
        let matches =
            |s: &TextureSlot| s.image.size.width.0 == w as i32 && s.image.size.height.0 == h as i32;
        self.slots
            .retain(|s| matches(s) || Arc::strong_count(&s.image) > 1);
        if let Some(i) = self
            .slots
            .iter()
            .position(|s| matches(s) && Arc::strong_count(&s.image) == 1)
        {
            return Ok(Some(&self.slots[i]));
        }
        if self.slots.len() == MAX_TEXTURES {
            return Ok(None);
        }
        self.slots.push(self.create_slot(w, h)?);
        Ok(self.slots.last())
    }

    fn render_texture(
        f: &Fns,
        rctx: *mut mpv_render_context,
        texture: &ID3D11Texture2D,
    ) -> Result<()> {
        let mut fbo = Fbo {
            tex: texture.as_raw(),
        };
        let mut no_block: c_int = 0;
        let mut params = [
            mpv_render_param {
                kind: RP_D3D11_FBO,
                data: (&mut fbo as *mut Fbo).cast(),
            },
            mpv_render_param {
                kind: RP_BLOCK_FOR_TARGET_TIME,
                data: (&mut no_block as *mut c_int).cast(),
            },
            mpv_render_param {
                kind: 0,
                data: std::ptr::null_mut(),
            },
        ];
        let rc = unsafe { (f.rc_render)(rctx, params.as_mut_ptr()) };
        ensure!(rc >= 0, "D3D11 render: {}", err_str(rc));
        Ok(())
    }

    fn skip(f: &Fns, rctx: *mut mpv_render_context) {
        let mut skip: c_int = 1;
        let mut no_block: c_int = 0;
        let mut params = [
            mpv_render_param {
                kind: RP_SKIP_RENDERING,
                data: (&mut skip as *mut c_int).cast(),
            },
            mpv_render_param {
                kind: RP_BLOCK_FOR_TARGET_TIME,
                data: (&mut no_block as *mut c_int).cast(),
            },
            mpv_render_param {
                kind: 0,
                data: std::ptr::null_mut(),
            },
        ];
        unsafe { (f.rc_render)(rctx, params.as_mut_ptr()) };
    }

    pub(super) fn render(
        &mut self,
        f: &Fns,
        rctx: *mut mpv_render_context,
        w: u32,
        h: u32,
        sample_ms: u64,
    ) -> Result<Option<VideoFrame>> {
        unsafe {
            self.compositor.GetDeviceRemovedReason()?;
            self.device.GetDeviceRemovedReason()?;
        }
        let Some(slot) = self.slot(w, h)? else {
            Self::skip(f, rctx);
            return Ok(None);
        };
        let mutex = slot.mutex.clone();
        let texture = slot.texture.clone();
        let view = slot.view.clone();
        let image = Arc::new(RenderImage::from_d3d11(slot.image.clone()));
        let Some(guard) = D3D11TextureGuard::acquire(&mutex, 5)? else {
            Self::skip(f, rctx);
            return Ok(None);
        };
        Self::render_texture(f, rctx, &texture)?;
        unsafe {
            self.context
                .OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>)
        };

        // Only optional ambient colour and automatic crop need CPU pixels.
        // Transfer at most a small thumbnail, never the displayed frame.
        let (data, sample_size) = match self.analysis(&view, w, h, sample_ms) {
            Ok(sample) => sample,
            Err(e) => {
                eprintln!("[mpv] GPU picture analysis: {e}");
                self.sample = None;
                self.last_sample = Some(Instant::now());
                (Vec::new(), (0, 0))
            }
        };
        unsafe { self.context.Flush() };
        drop(guard);
        Ok(Some(VideoFrame {
            width: w,
            height: h,
            data,
            sample_size,
            image: Some(image),
            picture_serial: 0,
        }))
    }

    fn analysis(
        &mut self,
        view: &ID3D11ShaderResourceView,
        w: u32,
        h: u32,
        interval_ms: u64,
    ) -> Result<(Vec<u8>, (u32, u32))> {
        if interval_ms == 0 {
            self.sample = None;
            self.last_sample = None;
            return Ok((Vec::new(), (0, 0)));
        }
        let scale = (256.0 / w.max(h) as f32).min(1.0);
        let dims = (
            ((w as f32 * scale).round() as u32).max(16),
            ((h as f32 * scale).round() as u32).max(16),
        );
        if self.sample.as_ref().is_some_and(|s| s.size != dims) {
            self.sample = None;
        }
        if self.sample.is_none() {
            self.sample = Some(Sample::new(&self.device, dims)?);
        }
        let sample = self.sample.as_mut().unwrap();
        let mut output = (Vec::new(), (0, 0));
        if sample.pending {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let result = unsafe {
                self.context.Map(
                    &sample.staging,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                )
            };
            match result {
                Ok(()) => {
                    let row = dims.0 as usize * 4;
                    let mut pixels = Vec::with_capacity(row * dims.1 as usize);
                    for y in 0..dims.1 as usize {
                        let src = unsafe {
                            (mapped.pData as *const u8).add(y * mapped.RowPitch as usize)
                        };
                        pixels.extend_from_slice(unsafe { std::slice::from_raw_parts(src, row) });
                    }
                    unsafe { self.context.Unmap(&sample.staging, 0) };
                    sample.pending = false;
                    output = (pixels, dims);
                }
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(output),
                Err(e) => return Err(e.into()),
            }
        }
        if self
            .last_sample
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(interval_ms))
        {
            if self.analysis_shader.is_none() {
                self.analysis_shader = Some(create_analysis_shader(&self.device)?);
            }
            // Sample the already-rendered GPU texture; do not make mpv draw
            // another frame or copy its full-size image.
            unsafe {
                self.context
                    .CSSetShader(self.analysis_shader.as_ref(), None);
                self.context
                    .CSSetShaderResources(0, Some(&[Some(view.clone())]));
                self.context.CSSetUnorderedAccessViews(
                    0,
                    1,
                    Some(&Some(sample.view.clone())),
                    None,
                );
                self.context
                    .Dispatch(dims.0.div_ceil(8), dims.1.div_ceil(8), 1);
                self.context
                    .CSSetUnorderedAccessViews(0, 1, Some(&None), None);
                self.context.CSSetShaderResources(0, Some(&[None]));
                self.context.CSSetShader(None::<&ID3D11ComputeShader>, None);
                self.context.CopyResource(&sample.staging, &sample.target);
            }
            sample.pending = true;
            self.last_sample = Some(Instant::now());
        }
        Ok(output)
    }
}

impl Sample {
    fn new(device: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            ..Default::default()
        };
        let mut target = None;
        let mut staging = None;
        let mut view = None;
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut target))?;
            let target = target.context("Missing analysis texture")?;
            device.CreateUnorderedAccessView(&target, None, Some(&mut view))?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            Ok(Self {
                target,
                staging: staging.context("Missing analysis staging texture")?,
                view: view.context("Missing analysis texture view")?,
                size,
                pending: false,
            })
        }
    }
}

fn create_analysis_shader(device: &ID3D11Device) -> Result<ID3D11ComputeShader> {
    let source = include_bytes!("sample.hlsl");
    let mut blob = None;
    unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None::<&ID3DInclude>,
            s!("main"),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            None,
        )?;
        let blob = blob.context("Missing analysis shader bytecode")?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let mut shader = None;
        device.CreateComputeShader(bytes, None::<&ID3D11ClassLinkage>, Some(&mut shader))?;
        shader.context("Missing analysis shader")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::Path, sync::mpsc, time::Duration};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;

    fn compositor_device() -> ID3D11Device {
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None::<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
        }
        device.unwrap()
    }

    fn next_picture(
        mpv: &Mpv,
        rx: &mpsc::Receiver<MpvEvent>,
        predicate: impl Fn(&VideoFrame) -> bool,
    ) -> VideoFrame {
        let deadline = Instant::now() + Duration::from_secs(8);
        while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            match event {
                MpvEvent::Frame => {
                    if let Some(frame) = mpv.take_frame().filter(|frame| predicate(frame)) {
                        return frame;
                    }
                }
                MpvEvent::RenderFailed(error) => panic!("GPU renderer: {error}"),
                MpvEvent::EndFile {
                    error: Some(error), ..
                } => panic!("Playback: {error}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "timed out waiting for picture");
        }
        panic!("no picture");
    }

    // Read one pixel of the shared texture on the compositor's device to verify
    // synchronization and color. The production presentation path never maps it.
    fn center_pixel(image: &D3D11Image) -> [u8; 4] {
        unsafe {
            let context = image.device.GetImmediateContext().unwrap();
            let source = image.view.GetResource().unwrap();
            let mut staging = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 1,
                Height: 1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            image
                .device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            let _guard = D3D11TextureGuard::acquire(&image.mutex, 1000)
                .unwrap()
                .unwrap();
            let x = image.size.width.0 as u32 / 2;
            let y = image.size.height.0 as u32 / 2;
            let area = D3D11_BOX {
                left: x,
                right: x + 1,
                top: y,
                bottom: y + 1,
                front: 0,
                back: 1,
            };
            context.CopySubresourceRegion(&staging, 0, 0, 0, 0, &source, 0, Some(&area));
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let pixel = *mapped.pData.cast::<[u8; 4]>();
            context.Unmap(&staging, 0);
            context.Flush();
            pixel
        }
    }

    fn is_red(pixel: &[u8]) -> bool {
        pixel[2] > 170 && pixel[0] < 60 && pixel[1] < 60
    }

    #[test]
    #[ignore = "requires libmpv 0.42+, D3D11 video hardware and local red test clips"]
    fn native_decode_shared_texture() {
        let clips = std::env::var("RUSTTUBE_D3D11_TEST_CLIPS")
            .expect("semicolon-separated paths to red video clips");
        for clip in clips.split(';') {
            assert!(Path::new(clip).is_file());
            let (tx, rx) = mpsc::channel();
            let device = compositor_device();
            let adapter = unsafe {
                device
                    .cast::<IDXGIDevice>()
                    .unwrap()
                    .GetAdapter()
                    .unwrap()
                    .GetDesc()
                    .unwrap()
            };
            eprintln!(
                "Adapter: {}",
                String::from_utf16_lossy(&adapter.Description).trim_end_matches('\0')
            );
            let mpv = Mpv::new_inner(
                &[
                    ("vo", "libmpv"),
                    ("hwdec", "auto-copy"),
                    ("idle", "yes"),
                    ("keep-open", "yes"),
                    ("config", "no"),
                    ("load-scripts", "no"),
                    ("ytdl", "no"),
                    ("aid", "no"),
                ],
                Some(device),
                move |event| {
                    let _ = tx.send(event);
                },
            )
            .unwrap();
            assert!(mpv.gpu_rendering, "libmpv D3D11 renderer unavailable");
            mpv.command(&["loadfile", clip]).unwrap();
            let frame = next_picture(&mpv, &rx, |f| f.has_gpu_image() && f.picture_serial > 2);
            assert!(
                frame.data.is_empty(),
                "ordinary playback produced CPU pixels"
            );
            let image = frame.into_image().unwrap();
            assert!(image.as_bytes(0).is_none());
            let shared = image.d3d11_image().unwrap();
            let pixel = center_pixel(shared);
            assert!(is_red(&pixel), "Unexpected shared BGRA pixel {pixel:?}");
            let mode = mpv.get_string("hwdec-current").unwrap_or_default();
            assert_eq!(mode, "d3d11va", "hardware decode must remain GPU-resident");
            eprintln!("{clip}: {mode}, pixel={pixel:?}, CPU frame bytes=0");
            mpv.set_analysis_interval(100);
            let sample = next_picture(&mpv, &rx, |f| !f.data.is_empty());
            assert!(sample.data.len() <= 256 * 256 * 4);
            let (w, h) = sample.sample_size;
            let center = ((h / 2 * w + w / 2) * 4) as usize;
            assert!(
                is_red(&sample.data[center..center + 4]),
                "analysis sample color mismatch"
            );
            mpv.set_analysis_interval(0);
            mpv.set_flag("pause", true);
            mpv.set_render_size(800, 450);
            let resized = next_picture(&mpv, &rx, |f| f.width == 800 && f.height == 450);
            assert!(resized.data.is_empty());
            let resized = resized.into_image().unwrap();
            assert!(!Arc::ptr_eq(shared, resized.d3d11_image().unwrap()));
            assert!(
                is_red(&center_pixel(shared)),
                "held picture was overwritten"
            );
            assert!(is_red(&center_pixel(resized.d3d11_image().unwrap())));
            eprintln!("Analysis sample and held/resized picture passed.");
        }
    }
}
