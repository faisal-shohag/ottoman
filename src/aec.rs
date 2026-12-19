//! Echo-cancelled microphone through the Windows Voice Capture DSP (`CWMAudioAEC`) in source mode: it opens the
//! default microphone and the default speaker's loopback itself, removes Ottoman's own voice from the mic, and
//! hands out 16 kHz mono PCM16. With it the mic can stay open while Ottoman speaks, so the user can talk over it.
//! The speaker loopback only yields data while something renders, so it relies on `audio`'s always-on speaker stream.

use std::{
    cell::{Cell, RefCell},
    mem::ManuallyDrop,
};

use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, PROPERTYKEY, VARIANT_BOOL},
        Media::{
            Audio::{WAVE_FORMAT_PCM, WAVEFORMATEX},
            DxMediaObjects::{
                DMO_MEDIA_TYPE, DMO_OUTPUT_DATA_BUFFER, DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE, IMediaBuffer, IMediaBuffer_Impl, IMediaObject, MoFreeMediaType,
                MoInitMediaType,
            },
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, StructuredStorage::PROPVARIANT},
            Variant::{VT_BOOL, VT_I4},
        },
        UI::Shell::PropertiesSystem::IPropertyStore,
    },
    core::{GUID, Interface},
};
use windows_core::{BOOL, ComObject, implement};

const CLSID_CWMAUDIOAEC: GUID = GUID::from_u128(0x745057c7_f353_4f2d_a7ee_58434477730e);
const MEDIATYPE_AUDIO: GUID = GUID::from_u128(0x73647561_0000_0010_8000_00aa00389b71);
const MEDIASUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const FORMAT_WAVEFORMATEX: GUID = GUID::from_u128(0x05589f81_c356_11ce_bf01_00aa0055595a);
/// MFPKEY_WMAAECMA_* property ids (wmcodecdsp.h): PID_FIRST_USABLE (2) + n.
const AEC_PROPS: GUID = GUID::from_u128(0x6f52c567_0360_4bd2_9617_ccbf1421c939);
const SYSTEM_MODE: u32 = 2;
const DEVICE_INDEXES: u32 = 4;
const FEATURE_MODE: u32 = 5;
const FEATR_NS: u32 = 8;
const FEATR_AGC: u32 = 9;
const SINGLE_CHANNEL_AEC: i32 = 0;
const RATE: u32 = 16_000;
/// One second of output, far more than one 10 ms read produces.
const CAP: usize = RATE as usize * 2;

#[implement(IMediaBuffer)]
struct Buffer {
    data: RefCell<Vec<u8>>,
    len: Cell<u32>,
}

impl IMediaBuffer_Impl for Buffer_Impl {
    fn SetLength(&self, n: u32) -> windows_core::Result<()> {
        if n as usize > CAP {
            return Err(E_INVALIDARG.into());
        }
        self.len.set(n);
        Ok(())
    }

    fn GetMaxLength(&self) -> windows_core::Result<u32> {
        Ok(CAP as u32)
    }

    fn GetBufferAndLength(&self, buf: *mut *mut u8, len: *mut u32) -> windows_core::Result<()> {
        // SAFETY: the DSP passes valid out-pointers or null; the Vec is never resized, so its pointer stays valid.
        unsafe {
            if !buf.is_null() {
                *buf = self.data.borrow_mut().as_mut_ptr();
            }
            if !len.is_null() {
                *len = self.len.get();
            }
        }
        Ok(())
    }
}

fn prop_i32(v: i32) -> PROPVARIANT {
    let mut p = PROPVARIANT::default();
    // SAFETY: writes the VT_I4 member of a zeroed PROPVARIANT.
    unsafe {
        let inner = &mut *p.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = v;
    }
    p
}

fn prop_bool(v: bool) -> PROPVARIANT {
    let mut p = PROPVARIANT::default();
    // SAFETY: writes the VT_BOOL member of a zeroed PROPVARIANT.
    unsafe {
        let inner = &mut *p.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_BOOL(if v { -1 } else { 0 });
    }
    p
}

/// A running echo canceller. Not `Send`: create and use it on one thread that has initialised COM.
pub struct Aec {
    dmo: IMediaObject,
    buffer: ComObject<Buffer>,
}

impl Aec {
    pub fn new() -> Result<Self, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("Echo cancellation unavailable ({what}: {})", err.message());
        // SAFETY: COM calls on the caller's thread; the media type is freed before returning.
        unsafe {
            let dmo: IMediaObject = CoCreateInstance(&CLSID_CWMAUDIOAEC, None, CLSCTX_INPROC_SERVER).map_err(e("create"))?;
            let props: IPropertyStore = dmo.cast().map_err(e("properties"))?;
            let key = |pid| PROPERTYKEY { fmtid: AEC_PROPS, pid };
            props.SetValue(&key(SYSTEM_MODE), &prop_i32(SINGLE_CHANNEL_AEC)).map_err(e("mode"))?;
            // Default speaker (high word) and default microphone (low word).
            props.SetValue(&key(DEVICE_INDEXES), &prop_i32(-1)).map_err(e("devices"))?;
            // Feature mode lets us turn on noise suppression and gain control, which help Gemini's voice detection.
            if props.SetValue(&key(FEATURE_MODE), &prop_bool(true)).is_ok() {
                let _ = props.SetValue(&key(FEATR_NS), &prop_i32(1));
                let _ = props.SetValue(&key(FEATR_AGC), &prop_bool(true));
            }
            let mut mt = DMO_MEDIA_TYPE::default();
            MoInitMediaType(&mut mt, size_of::<WAVEFORMATEX>() as u32).map_err(e("media type"))?;
            mt.majortype = MEDIATYPE_AUDIO;
            mt.subtype = MEDIASUBTYPE_PCM;
            mt.bFixedSizeSamples = BOOL(1);
            mt.formattype = FORMAT_WAVEFORMATEX;
            *(mt.pbFormat as *mut WAVEFORMATEX) = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let set = dmo.SetOutputType(0, Some(&mt), 0);
            let _ = MoFreeMediaType(&mut mt);
            set.map_err(e("format"))?;
            dmo.AllocateStreamingResources().map_err(e("start"))?;
            let buffer = ComObject::new(Buffer { data: RefCell::new(vec![0; CAP]), len: Cell::new(0) });
            Ok(Self { dmo, buffer })
        }
    }

    /// Echo-cancelled samples captured since the last call (16 kHz mono). Call about every 10 ms.
    pub fn read(&mut self) -> Result<Vec<i16>, String> {
        let mut out = vec![];
        loop {
            self.buffer.len.set(0);
            let mut slot =
                [DMO_OUTPUT_DATA_BUFFER { pBuffer: ManuallyDrop::new(Some(self.buffer.to_interface())), dwStatus: 0, rtTimestamp: 0, rtTimelength: 0 }];
            let mut status = 0u32;
            // SAFETY: one output buffer for the DSP's one output stream; our reference is released right after.
            let r = unsafe { self.dmo.ProcessOutput(0, &mut slot, &mut status) };
            let more = slot[0].dwStatus & DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE.0 as u32 != 0;
            // SAFETY: drops the interface reference we put in the slot.
            unsafe { ManuallyDrop::drop(&mut slot[0].pBuffer) };
            r.map_err(|e| format!("Echo cancellation stopped: {}", e.message()))?;
            let n = self.buffer.len.get() as usize;
            let data = self.buffer.data.borrow();
            out.extend(data[..n].as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)));
            if !more {
                return Ok(out);
            }
        }
    }
}

impl Drop for Aec {
    fn drop(&mut self) {
        // SAFETY: releases the DSP's devices.
        let _ = unsafe { self.dmo.FreeStreamingResources() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a microphone and a speaker: `cargo test --lib aec -- --ignored`.
    #[test]
    #[ignore]
    fn captures_echo_cancelled_audio() {
        // SAFETY: COM for this test thread.
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        // Loopback capture only produces data while something renders, as Ottoman's always-on speaker stream does.
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let dev = cpal::default_host().default_output_device().expect("speaker");
        let out = dev.build_output_stream(&dev.default_output_config().unwrap().into(), |d: &mut [f32], _| d.fill(0.0), |_| {}, None).unwrap();
        out.play().unwrap();
        let mut aec = Aec::new().expect("start");
        let mut n = 0;
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            n += aec.read().expect("read").len();
        }
        // About a second of 16 kHz audio (the DSP warms up first).
        assert!(n > 8_000, "{n} samples");
    }
}
