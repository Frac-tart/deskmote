use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Foundation::{E_FAIL, HMODULE, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            Dxgi::Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
            },
        },
    },
    core::{Interface, Result},
};

pub struct Scaler {
    context: ID3D11DeviceContext,
    video: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input: ID3D11Texture2D,
    output: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output_view: ID3D11VideoProcessorOutputView,
    sizes: [u32; 4],
}

impl Scaler {
    pub fn new(
        sizes: [u32; 4],
        existing: Option<(&ID3D11Device, &ID3D11DeviceContext)>,
    ) -> Result<Self> {
        let [sw, sh, w, h] = sizes;
        unsafe {
            let (device, context) = if let Some((device, context)) = existing {
                (device.clone(), context.clone())
            } else {
                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
                (device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?)
            };
            let video = context.cast::<ID3D11VideoContext>()?;
            let engine = device.cast::<ID3D11VideoDevice>()?;
            let fps = DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            };
            let enumerator =
                engine.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: fps,
                    InputWidth: sw,
                    InputHeight: sh,
                    OutputFrameRate: fps,
                    OutputWidth: w,
                    OutputHeight: h,
                    Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
                })?;
            let processor = engine.CreateVideoProcessor(&enumerator, 0)?;
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: sw,
                Height: sh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let mut input = None;
            device.CreateTexture2D(&desc, None, Some(&mut input))?;
            let input = input.ok_or(E_FAIL)?;
            let mut input_view = None;
            engine.CreateVideoProcessorInputView(
                &input,
                &enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut input_view),
            )?;
            desc.Width = w;
            desc.Height = h;
            desc.Format = DXGI_FORMAT_NV12;
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            let mut output = None;
            device.CreateTexture2D(&desc, None, Some(&mut output))?;
            let output = output.ok_or(E_FAIL)?;
            let mut output_view = None;
            engine.CreateVideoProcessorOutputView(
                &output,
                &enumerator,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut output_view),
            )?;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            Ok(Self {
                context,
                video,
                processor,
                input,
                output,
                staging: staging.ok_or(E_FAIL)?,
                input_view: input_view.ok_or(E_FAIL)?,
                output_view: output_view.ok_or(E_FAIL)?,
                sizes,
            })
        }
    }

    pub fn matches(&self, sizes: [u32; 4]) -> bool {
        self.sizes == sizes
    }

    pub fn scale(
        &self,
        texture: Option<&ID3D11Texture2D>,
        pixels: &[u8],
        crop: RECT,
    ) -> Result<Vec<u8>> {
        let [sw, sh, w, h] = self.sizes;
        if pixels.len() != sw as usize * sh as usize * 4 {
            return Err(E_FAIL.into());
        }
        unsafe {
            if let Some(texture) = texture {
                self.context.CopyResource(&self.input, texture);
            } else {
                self.context.UpdateSubresource(
                    &self.input,
                    0,
                    None,
                    pixels.as_ptr().cast(),
                    sw * 4,
                    0,
                );
            }
            self.video
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&crop));
            let dest = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            self.video
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dest));
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
                ..Default::default()
            };
            let result = self.video.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
            self.context.CopyResource(&self.staging, &self.output);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let stride = mapped.RowPitch as usize;
            let rows = (h + h / 2) as usize;
            let bytes = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * rows);
            let mut data = Vec::with_capacity(w as usize * rows);
            for row in bytes.chunks_exact(stride) {
                data.extend_from_slice(&row[..w as usize]);
            }
            self.context.Unmap(&self.staging, 0);
            Ok(data)
        }
    }
}
