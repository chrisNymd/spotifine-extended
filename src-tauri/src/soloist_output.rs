//! Soloist accepts WASAPI endpoint IDs. Query the driver without opening a stream.

#[derive(Clone, Debug, serde::Serialize, PartialEq, Eq)]
pub(crate) struct SoloistOutput {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    /// Driver format support only. Exclusive access may still be denied at Play.
    pub supports_44100: Option<bool>,
}

#[cfg(not(windows))]
pub(crate) fn outputs() -> Result<Vec<SoloistOutput>, String> {
    Ok(Vec::new())
}

#[cfg(windows)]
pub(crate) fn outputs() -> Result<Vec<SoloistOutput>, String> {
    wasapi::enumerate().map_err(|e| format!("Could not list Windows audio outputs: {e}"))
}

#[cfg(windows)]
mod wasapi {
    use super::SoloistOutput;
    use std::mem::size_of;
    use windows::core::{Result, HRESULT, PWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_OK};
    use windows::Win32::Media::Audio::{
        eMultimedia, eRender, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_SHAREMODE_EXCLUSIVE, DEVICE_STATE_ACTIVE,
        WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
    };
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::{
        KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
        StructuredStorage::PropVariantClear, CLSCTX_ALL, COINIT_APARTMENTTHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::PropVariantToStringAlloc;

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    // Both GetId and PropVariantToStringAlloc return COM-allocated, terminated strings.
    unsafe fn take_string(value: PWSTR) -> Option<String> {
        if value.is_null() {
            return None;
        }
        let text = unsafe { value.to_string() };
        unsafe { CoTaskMemFree(Some(value.as_ptr().cast())) };
        text.ok().filter(|s| !s.is_empty())
    }

    fn id(device: &IMMDevice) -> Option<String> {
        unsafe { take_string(device.GetId().ok()?) }
    }

    fn name(device: &IMMDevice) -> Option<String> {
        unsafe {
            let props = device.OpenPropertyStore(STGM_READ).ok()?;
            let mut value = props.GetValue(&PKEY_Device_FriendlyName).ok()?;
            let text = PropVariantToStringAlloc(&value);
            let _ = PropVariantClear(&mut value);
            take_string(text.ok()?)
        }
    }

    pub(super) fn enumerate() -> Result<Vec<SoloistOutput>> {
        // A pooled thread may already belong to another COM apartment.
        let _apartment = match unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) } {
            Ok(()) => Some(Apartment),
            Err(e) if e.code() == RPC_E_CHANGED_MODE => None,
            Err(e) => return Err(e),
        };
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let default = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }
            .ok()
            .as_ref()
            .and_then(id);
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
        let mut outputs = Vec::new();
        for i in 0..unsafe { devices.GetCount()? } {
            // Unplugging one endpoint during enumeration must not hide the rest.
            let Ok(device) = (unsafe { devices.Item(i) }) else {
                continue;
            };
            let Some(id) = id(&device) else { continue };
            let supports_44100 = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                .ok()
                .and_then(|client| {
                    check_44100(|wave| unsafe {
                        client.IsFormatSupported(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            std::ptr::addr_of!(wave.Format),
                            None,
                        )
                    })
                });
            outputs.push(SoloistOutput {
                is_default: default.as_ref() == Some(&id),
                id,
                name: name(&device).unwrap_or_else(|| format!("Audio output {}", i + 1)),
                supports_44100,
            });
        }
        Ok(outputs)
    }

    fn check_44100(mut query: impl FnMut(&WAVEFORMATEXTENSIBLE) -> HRESULT) -> Option<bool> {
        // Some stereo drivers accept only the shorter WAVEFORMATEX description.
        let mut unsupported = Some(false);
        for (subtype, bits, valid) in [
            (KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, 32, 32),
            (KSDATAFORMAT_SUBTYPE_PCM, 32, 32),
            (KSDATAFORMAT_SUBTYPE_PCM, 32, 24),
            (KSDATAFORMAT_SUBTYPE_PCM, 24, 24),
            (KSDATAFORMAT_SUBTYPE_PCM, 16, 16),
        ] {
            let align = 2 * bits / 8;
            let mut wave = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                    nChannels: 2,
                    nSamplesPerSec: 44_100,
                    nAvgBytesPerSec: 44_100 * u32::from(align),
                    nBlockAlign: align,
                    wBitsPerSample: bits,
                    cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
                },
                Samples: WAVEFORMATEXTENSIBLE_0 {
                    wValidBitsPerSample: valid,
                },
                dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
                SubFormat: subtype,
            };
            for extended in [true, false] {
                if !extended {
                    if valid != bits {
                        break;
                    }
                    wave.Format.cbSize = 0;
                    wave.Format.wFormatTag = if subtype == KSDATAFORMAT_SUBTYPE_PCM {
                        WAVE_FORMAT_PCM as u16
                    } else {
                        WAVE_FORMAT_IEEE_FLOAT as u16
                    };
                }
                match query(&wave) {
                    S_OK => return Some(true),
                    AUDCLNT_E_UNSUPPORTED_FORMAT => {}
                    _ => unsupported = None,
                }
            }
        }
        unsupported
    }

    #[test]
    fn exclusive_probe_handles_legacy_stereo_formats_and_driver_errors() {
        assert_eq!(check_44100(|_| AUDCLNT_E_UNSUPPORTED_FORMAT), Some(false));
        assert_eq!(check_44100(|_| windows::Win32::Foundation::E_FAIL), None);
        let supported = check_44100(|wave| {
            let f = wave.Format;
            if f.wFormatTag == WAVE_FORMAT_PCM as u16
                && f.wBitsPerSample == 16
                && f.cbSize == 0
                && f.nChannels == 2
                && f.nSamplesPerSec == 44_100
                && f.nAvgBytesPerSec == 176_400
            {
                S_OK
            } else {
                AUDCLNT_E_UNSUPPORTED_FORMAT
            }
        });
        assert_eq!(supported, Some(true));
    }
}
