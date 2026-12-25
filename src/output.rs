//! Whether Windows' sound output takes a stream now, and the sink for the output device chosen in Banana.
//!
//! `librespot`'s `rodio` sink opens the output on the player's own thread and panics when it can't, which ends that
//! thread. So the add-on tries the output first, the same way, and says why a play can't start: another program holds
//! the output for itself, or there is none. The output is asked for again at every play that needs a new player, so a
//! play after the listener picked another output in Windows finds that one.
//!
//! `librespot` opens only the default or the first device with a given name, and Windows can have several with one name.
//! [`DeviceSink`] opens the one Banana means. When that device is gone, or another program still holds it for itself
//! after the same tries as a busy default, the player uses the default.

use std::thread;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait};
use librespot_playback::{
    NUM_CHANNELS, SAMPLE_RATE,
    audio_backend::{Sink, SinkError, SinkResult},
    convert::Converter,
    decoder::AudioPacket,
};

use crate::protocol::{FailReason, OutputDevice};

/// Why the default output can't be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputProblem {
    /// Another program holds the output for itself: Windows says `AUDCLNT_E_DEVICE_IN_USE`.
    Busy,
    /// Windows has no output, or the one there went away.
    Missing,
    /// Anything else. Banana is told no reason.
    Other,
}

impl OutputProblem {
    /// The reason Banana gets for a play that failed this way.
    pub fn reason(self) -> Option<FailReason> {
        match self {
            Self::Busy => Some(FailReason::OutputBusy),
            Self::Missing => Some(FailReason::NoOutput),
            Self::Other => None,
        }
    }

    /// From the text of an error about the output: `cpal` passes Windows' code on as text, such as `0x8889000A`.
    pub fn from_text(text: &str) -> Self {
        // AUDCLNT_E_DEVICE_IN_USE.
        if text.to_ascii_uppercase().contains("8889000A") {
            Self::Busy
        } else {
            Self::Other
        }
    }

    fn from_build(error: &cpal::BuildStreamError) -> Self {
        match error {
            cpal::BuildStreamError::DeviceNotAvailable => Self::Missing,
            cpal::BuildStreamError::BackendSpecific { err } => Self::from_text(&err.description),
            _ => Self::Other,
        }
    }
}

/// Tries the device Banana chose, or Windows' default without one. A chosen device Windows doesn't have is `Missing`.
pub fn check(chosen: Option<&OutputDevice>) -> Result<(), OutputProblem> {
    match chosen {
        Some(chosen) => try_stream(&find(chosen).ok_or(OutputProblem::Missing)?),
        None => check_default(),
    }
}

/// Tries Windows' default output.
pub fn check_default() -> Result<(), OutputProblem> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or(OutputProblem::Missing)?;
    try_stream(&device)
}

/// Tries `device` with a stream in its own format, which is dropped at once without being started, so no sound comes
/// out.
fn try_stream(device: &cpal::Device) -> Result<(), OutputProblem> {
    let config = device
        .default_output_config()
        .map_err(|error| match error {
            cpal::DefaultStreamConfigError::DeviceNotAvailable => OutputProblem::Missing,
            cpal::DefaultStreamConfigError::BackendSpecific { err } => {
                OutputProblem::from_text(&err.description)
            }
            _ => OutputProblem::Other,
        })?;
    let stream = device
        .build_output_stream_raw(
            &config.config(),
            config.sample_format(),
            |data: &mut cpal::Data, _| data.bytes_mut().fill(0),
            |_| {},
            None,
        )
        .map_err(|error| OutputProblem::from_build(&error))?;
    drop(stream);
    Ok(())
}

/// Which of the devices, by their names in Windows' order, is `wanted`: the `nth` one with its name. A device whose name
/// can't be read is never it.
pub fn pick(
    names: impl IntoIterator<Item = Option<String>>,
    wanted: &OutputDevice,
) -> Option<usize> {
    names
        .into_iter()
        .enumerate()
        .filter(|(_, name)| name.as_deref() == Some(wanted.name.as_str()))
        .nth(usize::try_from(wanted.nth).ok()?)
        .map(|(index, _)| index)
}

/// The output device Banana named, when Windows has it.
fn find(wanted: &OutputDevice) -> Option<cpal::Device> {
    let devices: Vec<cpal::Device> = cpal::default_host().output_devices().ok()?.collect();
    let index = pick(devices.iter().map(|device| device.name().ok()), wanted)?;
    devices.into_iter().nth(index)
}

/// `librespot`'s `rodio` sink, on the device Banana chose. It differs in that it opens the device by name and place, and
/// gives up quietly where `librespot`'s panics and logs the device's name.
pub struct DeviceSink {
    sink: rodio::Sink,
    _stream: rodio::OutputStream,
}

impl DeviceSink {
    /// Opens `wanted` with the format `librespot` asks of its own sink. None when it is gone or won't take a stream.
    pub fn open(wanted: &OutputDevice) -> Option<Self> {
        let device = find(wanted)?;
        // As `librespot`: stereo at 44.1 kHz, else at the device's rate (`rodio` resamples), else its own format.
        let default_config = device.default_output_config().ok()?;
        let config = device
            .supported_output_configs()
            .ok()?
            .find(|config| config.channels() == cpal::ChannelCount::from(NUM_CHANNELS))
            .and_then(|config| {
                config
                    .try_with_sample_rate(cpal::SampleRate(SAMPLE_RATE))
                    .or_else(|| config.try_with_sample_rate(default_config.sample_rate()))
            })
            .unwrap_or(default_config);
        let mut stream = rodio::OutputStreamBuilder::default()
            .with_device(device.clone())
            .with_config(&config.config())
            // `AudioFormat::default()`, which the player is made with.
            .with_sample_format(cpal::SampleFormat::I16)
            .open_stream()
            .or_else(|_| rodio::OutputStreamBuilder::from_device(device)?.open_stream_or_fallback())
            .ok()?;
        stream.log_on_drop(false);
        let sink = rodio::Sink::connect_new(stream.mixer());
        Some(Self {
            sink,
            _stream: stream,
        })
    }
}

impl Sink for DeviceSink {
    fn start(&mut self) -> SinkResult<()> {
        self.sink.play();
        Ok(())
    }

    fn stop(&mut self) -> SinkResult<()> {
        self.sink.sleep_until_end();
        self.sink.pause();
        Ok(())
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        let samples = packet
            .samples()
            .map_err(|error| SinkError::OnWrite(error.to_string()))?;
        let samples: &[f32] = &converter.f64_to_f32(samples);
        self.sink.append(rodio::buffer::SamplesBuffer::new(
            cpal::ChannelCount::from(NUM_CHANNELS),
            SAMPLE_RATE,
            samples,
        ));
        // About half a second waits in the sink, as in `librespot`'s.
        while self.sink.len() > 26 {
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_windows_busy_code_says_busy() {
        assert_eq!(OutputProblem::from_text("0x8889000A"), OutputProblem::Busy);
        assert_eq!(
            OutputProblem::from_text(
                "StreamError(BuildStreamError(BackendSpecific { err: BackendSpecificError { description: \"0x8889000a\" } }))"
            ),
            OutputProblem::Busy
        );
        assert_eq!(OutputProblem::from_text("0x88890004"), OutputProblem::Other);
        assert_eq!(OutputProblem::from_text(""), OutputProblem::Other);
        assert_eq!(
            OutputProblem::from_build(&cpal::BuildStreamError::DeviceNotAvailable),
            OutputProblem::Missing
        );
        assert_eq!(
            OutputProblem::from_build(&cpal::BuildStreamError::StreamConfigNotSupported),
            OutputProblem::Other
        );
    }

    #[test]
    fn the_device_is_the_nth_of_those_with_its_name_in_windows_order() {
        let names = || {
            [
                Some("Speakers".to_owned()),
                Some("Monitor".to_owned()),
                None,
                Some("Monitor".to_owned()),
            ]
        };
        let wanted = |name: &str, nth| OutputDevice {
            name: name.into(),
            nth,
        };
        assert_eq!(pick(names(), &wanted("Monitor", 0)), Some(1));
        assert_eq!(pick(names(), &wanted("Monitor", 1)), Some(3));
        assert_eq!(pick(names(), &wanted("Monitor", 2)), None);
        assert_eq!(pick(names(), &wanted("Speakers", 0)), Some(0));
        assert_eq!(pick(names(), &wanted("Headphones", 0)), None);
    }

    #[test]
    fn busy_and_missing_have_their_own_reasons() {
        assert_eq!(OutputProblem::Busy.reason(), Some(FailReason::OutputBusy));
        assert_eq!(OutputProblem::Missing.reason(), Some(FailReason::NoOutput));
        assert_eq!(OutputProblem::Other.reason(), None);
    }
}
