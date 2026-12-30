use crate::protocol::identified_frame;
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::E_FAIL,
        Media::{Audio::*, MediaFoundation::*},
        System::Com::*,
    },
    core::Result,
};

const RATE: u32 = 48_000;
const SAMPLES: u32 = 1024;
const PCM_FRAME: usize = 4;
const PCM_PACKET: usize = SAMPLES as usize * PCM_FRAME;
const MAX_QUEUED: usize = 9;

type Packets = Arc<Mutex<VecDeque<Vec<u8>>>>;
pub struct Audio {
    worker: Option<(Arc<AtomicBool>, Packets)>,
    bitrate: Arc<AtomicU32>,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            worker: None,
            bitrate: Arc::new(AtomicU32::new(128000)),
        }
    }
}
impl Audio {
    pub fn set(&mut self, enabled: bool) {
        if !enabled {
            if let Some((stop, _)) = self.worker.take() {
                stop.store(true, Ordering::Relaxed);
            }
        } else if self.worker.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            let packets = Packets::default();
            let (worker_stop, worker_packets) = (stop.clone(), packets.clone());
            let bitrate = self.bitrate.clone();
            thread::spawn(move || run(&worker_stop, &worker_packets, &bitrate));
            self.worker = Some((stop, packets));
        }
    }

    pub fn bitrate(&self, value: u32) {
        self.bitrate.store(value, Ordering::Relaxed);
    }

    pub fn drain(&self) -> Vec<Vec<u8>> {
        self.worker.as_ref().map_or_else(Vec::new, |(_, packets)| {
            packets.lock().unwrap().drain(..).collect()
        })
    }
}
impl Drop for Audio {
    fn drop(&mut self) {
        self.set(false);
    }
}

pub fn supported() -> bool {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return false;
        }
        let available = if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() {
            let available = Aac::new(128000).is_ok()
                && CoCreateInstance::<_, IMMDeviceEnumerator>(
                    &MMDeviceEnumerator,
                    None,
                    CLSCTX_INPROC_SERVER,
                )
                .and_then(|enumerator| enumerator.GetDefaultAudioEndpoint(eRender, eConsole))
                .is_ok();
            let _ = MFShutdown();
            available
        } else {
            false
        };
        CoUninitialize();
        available
    }
}

fn run(stop: &AtomicBool, packets: &Packets, bitrate: &AtomicU32) {
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return;
        }
        if MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() {
            let mut sequence = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let _ = capture(stop, packets, &mut sequence, bitrate);
                for _ in 0..20 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
            let _ = MFShutdown();
        }
        CoUninitialize();
    }
}

struct Loopback(IAudioClient);
impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Stop();
        }
    }
}

fn capture(
    stop: &AtomicBool,
    packets: &Packets,
    sequence: &mut u32,
    bitrate: &AtomicU32,
) -> Result<()> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let endpoint = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = endpoint_id(&endpoint)?;
        let (client, input_frame, resampler) = open_loopback(&endpoint)?;
        let reader: IAudioCaptureClient = client.GetService()?;
        let mut requested = bitrate.load(Ordering::Relaxed);
        let mut encoder = Aac::new(requested).or_else(|_| Aac::new(128000))?;
        client.Start()?;
        let _client = Loopback(client);
        let mut data = Vec::with_capacity(PCM_PACKET * 2);
        let mut captured = Vec::new();
        let mut input_samples = 0_i64;
        let mut check = Instant::now() + Duration::from_secs(1);
        while !stop.load(Ordering::Relaxed) {
            if Instant::now() >= check {
                let current = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                if endpoint_id(&current)? != id {
                    return Ok(());
                }
                check = Instant::now() + Duration::from_secs(1);
            }
            while !stop.load(Ordering::Relaxed) && reader.GetNextPacketSize()? != 0 {
                let mut ptr = std::ptr::null_mut();
                let (mut frames, mut flags) = (0, 0);
                reader.GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)?;
                let count = frames as usize * input_frame;
                captured.clear();
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || ptr.is_null() {
                    captured.resize(count, 0);
                } else {
                    captured.extend_from_slice(std::slice::from_raw_parts(ptr, count));
                }
                reader.ReleaseBuffer(frames)?;
                if let Some(transform) = &resampler {
                    let start = input_samples * 10_000_000 / i64::from(transform.rate);
                    input_samples += i64::from(frames);
                    let sample = pcm_sample(&captured)?;
                    sample.SetSampleTime(start)?;
                    sample.SetSampleDuration(
                        input_samples * 10_000_000 / i64::from(transform.rate) - start,
                    )?;
                    transform.mft.ProcessInput(0, &sample, 0)?;
                    transform.output(|bytes| data.extend_from_slice(bytes))?;
                } else {
                    data.extend_from_slice(&captured);
                }
                let whole = data.len() / PCM_PACKET * PCM_PACKET;
                let target = bitrate.load(Ordering::Relaxed);
                if target != requested {
                    requested = target;
                    if let Ok(candidate) = Aac::new(target) {
                        encoder = candidate;
                    }
                }
                for block in data[..whole].as_chunks::<PCM_PACKET>().0 {
                    for raw in encoder.encode(block)? {
                        *sequence = sequence.wrapping_add(1);
                        let mut queue = packets.lock().unwrap();
                        if queue.len() >= MAX_QUEUED {
                            queue.pop_front();
                        }
                        queue.push_back(identified_frame(4, *sequence, &raw));
                    }
                }
                data.drain(..whole);
            }
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

fn endpoint_id(device: &IMMDevice) -> Result<Vec<u16>> {
    unsafe {
        let id = device.GetId()?;
        let value = id.as_wide().to_vec();
        CoTaskMemFree(Some(id.0.cast()));
        Ok(value)
    }
}

fn pcm_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 1,
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * PCM_FRAME as u32,
        nBlockAlign: PCM_FRAME as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

fn open_loopback(endpoint: &IMMDevice) -> Result<(IAudioClient, usize, Option<AudioTransform>)> {
    unsafe {
        let client: IAudioClient = endpoint.Activate(CLSCTX_INPROC_SERVER, None)?;
        let pcm = pcm_format();
        if client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                1_000_000,
                0,
                &pcm,
                None,
            )
            .is_ok()
        {
            return Ok((client, PCM_FRAME, None));
        }
        let client: IAudioClient = endpoint.Activate(CLSCTX_INPROC_SERVER, None)?;
        let format = client.GetMixFormat()?;
        let result = (|| {
            let wave = format.read_unaligned();
            let rate = wave.nSamplesPerSec;
            let frame = wave.nBlockAlign as usize;
            if rate == 0 || frame == 0 {
                return Err(E_FAIL.into());
            }
            let input = MFCreateMediaType()?;
            MFInitMediaTypeFromWaveFormatEx(
                &input,
                format,
                size_of::<WAVEFORMATEX>() as u32 + u32::from(wave.cbSize),
            )?;
            let output = MFCreateMediaType()?;
            MFInitMediaTypeFromWaveFormatEx(&output, &pcm, size_of::<WAVEFORMATEX>() as u32)?;
            output.SetUINT32(&MF_MT_AUDIO_CHANNEL_MASK, 3)?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_AudioResamplerMediaObject, None, CLSCTX_INPROC_SERVER)?;
            mft.SetInputType(0, &input, 0)?;
            mft.SetOutputType(0, &output, 0)?;
            let resampler = AudioTransform::new(mft, 48_000 * PCM_FRAME as u32, rate)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                format,
                None,
            )?;
            Ok((client, frame, Some(resampler)))
        })();
        CoTaskMemFree(Some(format.cast()));
        result
    }
}

fn pcm_sample(pcm: &[u8]) -> Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample()?;
        let buffer = MFCreateMemoryBuffer(pcm.len() as u32)?;
        let mut ptr = std::ptr::null_mut();
        buffer.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, pcm.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(pcm.len() as u32)?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

struct AudioTransform {
    mft: IMFTransform,
    capacity: u32,
    rate: u32,
    alignment: u32,
    provides_samples: bool,
}

impl AudioTransform {
    fn new(mft: IMFTransform, capacity: u32, rate: u32) -> Result<Self> {
        unsafe {
            let info = mft.GetOutputStreamInfo(0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                mft,
                capacity: capacity.max(info.cbSize),
                rate,
                alignment: info.cbAlignment,
                provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
            })
        }
    }

    fn output(&self, mut append: impl FnMut(&[u8])) -> Result<()> {
        unsafe {
            loop {
                let sample = if self.provides_samples {
                    None
                } else {
                    let sample = MFCreateSample()?;
                    let buffer = if self.alignment > 1 {
                        MFCreateAlignedMemoryBuffer(self.capacity, self.alignment - 1)?
                    } else {
                        MFCreateMemoryBuffer(self.capacity)?
                    };
                    sample.AddBuffer(&buffer)?;
                    Some(sample)
                };
                let mut outputs = [MFT_OUTPUT_DATA_BUFFER {
                    pSample: ManuallyDrop::new(sample),
                    ..Default::default()
                }];
                let result = self.mft.ProcessOutput(0, &mut outputs, &mut 0);
                let sample = ManuallyDrop::take(&mut outputs[0].pSample);
                ManuallyDrop::drop(&mut outputs[0].pEvents);
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    status => status?,
                }
                let buffer = sample.ok_or(E_FAIL)?.ConvertToContiguousBuffer()?;
                let mut len = 0;
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, Some(&mut len))?;
                if len != 0 {
                    append(std::slice::from_raw_parts(ptr, len as usize));
                }
                buffer.Unlock()?;
            }
        }
    }
}

struct Aac {
    transform: AudioTransform,
    samples: i64,
}
impl Aac {
    fn new(bitrate: u32) -> Result<Self> {
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
            for output in [true, false] {
                let ty = MFCreateMediaType()?;
                ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                ty.SetGUID(
                    &MF_MT_SUBTYPE,
                    if output {
                        &MFAudioFormat_AAC
                    } else {
                        &MFAudioFormat_PCM
                    },
                )?;
                ty.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                ty.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                ty.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                if output {
                    ty.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
                    ty.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                    ty.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
                    transform.SetOutputType(0, &ty, 0)?;
                } else {
                    ty.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, PCM_FRAME as u32)?;
                    ty.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * PCM_FRAME as u32)?;
                    transform.SetInputType(0, &ty, 0)?;
                }
            }
            Ok(Self {
                transform: AudioTransform::new(transform, 8192, RATE)?,
                samples: 0,
            })
        }
    }

    fn encode(&mut self, pcm: &[u8]) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let sample = pcm_sample(pcm)?;
            let start = self.samples * 10_000_000 / i64::from(RATE);
            self.samples += i64::from(SAMPLES);
            sample.SetSampleTime(start)?;
            sample.SetSampleDuration(self.samples * 10_000_000 / i64::from(RATE) - start)?;
            self.transform.mft.ProcessInput(0, &sample, 0)?;
            let mut packets = Vec::new();
            self.transform
                .output(|bytes| packets.push(bytes.to_vec()))?;
            Ok(packets)
        }
    }
}
