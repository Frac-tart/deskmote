use crate::protocol::{Avc, Config};
use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Foundation::{E_FAIL, S_OK},
        Media::MediaFoundation::*,
        System::{Com::*, Variant::VARIANT},
    },
    core::{GUID, Interface, Result},
};

fn supports(api: &ICodecAPI, key: &GUID) -> bool {
    // COM uses S_FALSE for unsupported properties. Result<()> treats it as success.
    unsafe { (Interface::vtable(api).IsSupported)(Interface::as_raw(api), key) == S_OK }
}

pub struct Encoder {
    mft: IMFTransform,
    capacity: u32,
    time: i64,
    duration: i64,
    avc: Avc,
    api: Option<ICodecAPI>,
}
impl Encoder {
    pub fn new(w: u32, h: u32, c: Config) -> Result<Self> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)?;
            if let Ok(a) = mft.GetAttributes() {
                let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let api = mft.cast::<ICodecAPI>().ok();
            if let Some(api) = &api {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                if supports(api, &CODECAPI_AVEncMPVGOPSize) {
                    let _ =
                        api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(i32::MAX as u32));
                }
            }
            for output in [true, false] {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(
                    &MF_MT_SUBTYPE,
                    if output {
                        &MFVideoFormat_H264
                    } else {
                        &MFVideoFormat_NV12
                    },
                )?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                t.SetUINT64(&MF_MT_FRAME_RATE, ((c.fps as u64) << 32) | 1)?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as _)?;
                if output {
                    t.SetUINT32(&MF_MT_AVG_BITRATE, c.bitrate as _)?;
                    t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as _)?;
                    mft.SetOutputType(0, &t, 0)?;
                } else {
                    t.SetUINT32(&MF_MT_DEFAULT_STRIDE, w)?;
                    mft.SetInputType(0, &t, 0)?;
                }
            }
            let mut avc = Avc::default();
            let t = mft.GetOutputCurrentType(0)?;
            if let Ok(n) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                let mut b = vec![0; n as usize];
                t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None)?;
                avc.convert(0, &b);
            }
            let capacity = mft.GetOutputStreamInfo(0)?.cbSize.max(w * h * 2);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft,
                capacity,
                time: 0,
                duration: 10000000 / c.fps,
                avc,
                api,
            })
        }
    }
    fn set(&self, key: &GUID, value: u32) -> bool {
        self.api.as_ref().is_some_and(|api| unsafe {
            supports(api, key) && api.SetValue(key, &VARIANT::from(value)).is_ok()
        })
    }

    pub fn bitrate(&self, bitrate: u32) -> bool {
        self.set(&CODECAPI_AVEncCommonMeanBitRate, bitrate)
    }

    pub fn floor(&self, qp: u32) -> bool {
        self.set(&CODECAPI_AVEncVideoMinQP, qp)
    }

    pub fn keyframe(&self) -> bool {
        self.set(&CODECAPI_AVEncVideoForceKeyFrame, 1)
    }

    pub fn encode(&mut self, seq: u32, pixels: &[u8]) -> Result<Option<Vec<u8>>> {
        unsafe {
            let sample = MFCreateSample()?;
            let input = MFCreateMemoryBuffer(pixels.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            input.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr, pixels.len());
            input.Unlock()?;
            input.SetCurrentLength(pixels.len() as _)?;
            sample.AddBuffer(&input)?;
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.duration)?;
            self.time += self.duration;
            self.mft.ProcessInput(0, &sample, 0)?;
            let out = MFCreateSample()?;
            out.AddBuffer(&MFCreateMemoryBuffer(self.capacity)?)?;
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(Some(out)),
                ..Default::default()
            }];
            let status = self.mft.ProcessOutput(0, &mut buffers, &mut 0);
            let result = ManuallyDrop::take(&mut buffers[0].pSample);
            ManuallyDrop::drop(&mut buffers[0].pEvents);
            if let Err(e) = status {
                if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(None);
                }
                return Err(e);
            }
            let buffer = result.ok_or(E_FAIL)?.ConvertToContiguousBuffer()?;
            let mut len = 0;
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            if len == 0 {
                buffer.Unlock()?;
                return Ok(None);
            }
            let packet = self
                .avc
                .convert(seq, std::slice::from_raw_parts(ptr, len as usize));
            buffer.Unlock()?;
            Ok(packet)
        }
    }
}
