//! Audio capture with WASAPI as 48 kHz stereo float: the game's process and its
//! children only (process loopback, Windows 10 2004 and later), or the default
//! microphone. Voice chat in other programs and music players are not recorded.

use crate::recorder::buffer::{CHANNELS, SAMPLE_RATE};
use crate::recorder::mix::{self, Packet, Shared};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{implement, IUnknown, Interface, Ref, HRESULT};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A process and its children. With `full_volume`, at the game's own
    /// loudness rather than its level in the Windows volume mixer.
    Process {
        pid: u32,
        full_volume: bool,
    },
    Microphone,
}

/// Packets kept if nobody takes them (about two seconds).
const MAX_QUEUED_PACKETS: usize = 200;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// Captures `source` into `sink` until `stop` is set. Errors are passed to
/// `on_error` once; the thread then ends and the mixer fills silence.
pub fn spawn(
    source: Source,
    sink: Shared,
    stop: Arc<AtomicBool>,
    on_error: impl FnOnce(String) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || {
            // SAFETY: COM is initialised and uninitialised on this thread only.
            let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if let Err(e) = unsafe { capture(source, &sink, &stop) } {
                let what = match source {
                    Source::Process { .. } => "game sound",
                    Source::Microphone => "microphone",
                };
                on_error(format!("Could not record the {what}: {}", e.message()));
            }
            if init.is_ok() {
                // SAFETY: balances the successful CoInitializeEx above.
                unsafe { CoUninitialize() };
            }
        })
        .expect("spawn audio thread")
}

unsafe fn capture(source: Source, sink: &Shared, stop: &AtomicBool) -> windows::core::Result<()> {
    let client = match source {
        Source::Process { pid, .. } => process_client(pid)?,
        Source::Microphone => {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDefaultAudioEndpoint(eCapture, eConsole)?;
            device.Activate::<IAudioClient>(CLSCTX_ALL, None)?
        }
    };
    let block = CHANNELS * 4;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    // The audio engine converts whatever the device or game uses to this format.
    let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    if matches!(source, Source::Process { .. }) {
        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }
    // 200 ms engine buffer.
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
    let event = CreateEventW(None, false, false, None)?;
    let result = (|| {
        client.SetEventHandle(event)?;
        let reader: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let channels = usize::from(CHANNELS);
        let mut gain = 1.0f32;
        let mut gain_checked: Option<std::time::Instant> = None;
        while !stop.load(Ordering::Relaxed) {
            if let Source::Process {
                pid,
                full_volume: true,
            } = source
            {
                if gain_checked.is_none_or(|t| t.elapsed().as_secs() >= 1) {
                    gain = mixer_gain(pid);
                    gain_checked = Some(std::time::Instant::now());
                }
            }
            WaitForSingleObject(event, 50);
            while reader.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut buffer_flags = 0u32;
                // The capture time of the packet's first frame, in 100 ns ticks
                // of the performance counter.
                let mut at = 0u64;
                reader.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut buffer_flags,
                    None,
                    Some(&mut at),
                )?;
                let samples = frames as usize * channels;
                if at == 0 {
                    // No timestamp: the packet ends now.
                    at = super::ticks_now()
                        .saturating_sub(u64::from(frames) * mix::TICKS / u64::from(SAMPLE_RATE));
                }
                let pcm = if buffer_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0
                    || data.is_null()
                {
                    vec![0.0; samples]
                } else {
                    let pcm = std::slice::from_raw_parts(data as *const f32, samples);
                    pcm.iter().map(|s| s * gain).collect()
                };
                reader.ReleaseBuffer(frames)?;
                let mut queue = sink.lock().unwrap_or_else(|e| e.into_inner());
                queue.push(Packet { at, samples: pcm });
                // Nobody is taking packets (the writer stopped): keep the newest.
                let excess = queue.len().saturating_sub(MAX_QUEUED_PACKETS);
                queue.drain(..excess);
            }
        }
        client.Stop()
    })();
    let _ = CloseHandle(event);
    result
}

/// Process loopback records a game after its level in the Windows volume mixer,
/// which players often turn down to hear voice chat. With the `full_volume`
/// setting this gain undoes it, so the replay has the game's own loudness: the inverse of the highest mixer level of
/// the process's sessions on the active outputs, at most +20 dB.
unsafe fn mixer_gain(pid: u32) -> f32 {
    let level = (|| -> windows::core::Result<f32> {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let outputs = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut level: Option<f32> = None;
        for i in 0..outputs.GetCount()? {
            let Ok(manager) = outputs
                .Item(i)
                .and_then(|d| d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None))
            else {
                continue;
            };
            let sessions = manager.GetSessionEnumerator()?;
            for j in 0..sessions.GetCount()? {
                let Ok(session) = sessions
                    .GetSession(j)
                    .and_then(|s| s.cast::<IAudioSessionControl2>())
                else {
                    continue;
                };
                if session.GetProcessId().ok() != Some(pid) {
                    continue;
                }
                if let Ok(v) = session
                    .cast::<ISimpleAudioVolume>()
                    .and_then(|v| v.GetMasterVolume())
                {
                    level = Some(level.map_or(v, |l| l.max(v)));
                }
            }
        }
        Ok(level.unwrap_or(1.0))
    })()
    .unwrap_or(1.0);
    gain_for(level)
}

fn gain_for(level: f32) -> f32 {
    (1.0 / level.max(0.1)).clamp(1.0, 10.0)
}

/// Signals an event when the asynchronous activation finishes. It must be agile
/// (`#[implement]` objects are), since the system calls it from its own threads.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(isize);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        // SAFETY: the event outlives the activation; the activating thread waits for it.
        unsafe { SetEvent(HANDLE(self.0 as *mut _)) }
    }
}

/// An audio client capturing what `pid` and its child processes play.
unsafe fn process_client(pid: u32) -> windows::core::Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // The blob points at `params` on the stack. PROPVARIANT's Drop would free it
    // with PropVariantClear, so it is never dropped.
    let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    {
        let inner = &mut *prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &params as *const _ as *mut u8,
        };
    }
    let event = CreateEventW(None, false, false, None)?;
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(event.0 as isize).into();
    let result = (|| {
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &handler,
        )?;
        if WaitForSingleObject(event, 5000) != WAIT_OBJECT_0 {
            return Err(E_FAIL.into());
        }
        let mut hr = HRESULT(0);
        let mut unknown: Option<IUnknown> = None;
        operation.GetActivateResult(&mut hr, &mut unknown)?;
        hr.ok()?;
        unknown
            .ok_or_else(|| windows::core::Error::from(E_FAIL))?
            .cast()
    })();
    let _ = CloseHandle(event);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Captures a running process for three seconds and prints what arrived.
    #[test]
    fn mixer_gain_bounds() {
        assert_eq!(gain_for(1.0), 1.0);
        assert_eq!(gain_for(0.25), 4.0);
        assert_eq!(gain_for(0.0), 10.0);
        assert_eq!(gain_for(1.5), 1.0);
    }

    /// `REPLAYRACK_TEST_PID=<pid> cargo test --release capture_process -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn capture_process() {
        let pid: u32 = std::env::var("REPLAYRACK_TEST_PID")
            .unwrap()
            .parse()
            .unwrap();
        let sink: Shared = Arc::new(std::sync::Mutex::new(Default::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
        let e = errors.clone();
        let t = spawn(
            Source::Process {
                pid,
                full_volume: true,
            },
            sink.clone(),
            stop.clone(),
            move |m| e.lock().unwrap().push(m),
        );
        std::thread::sleep(Duration::from_secs(3));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let q = sink.lock().unwrap();
        let peak = q
            .iter()
            .flat_map(|p| &p.samples)
            .fold(0f32, |m, s| m.max(s.abs()));
        let n: usize = q.iter().map(|p| p.samples.len()).sum();
        println!(
            "samples {n} peak {peak} errors {:?}",
            errors.lock().unwrap()
        );
    }
}
