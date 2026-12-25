//! Whether Windows' default sound output takes a stream now.
//!
//! `librespot`'s `rodio` sink opens the output on the player's own thread and panics when it can't, which ends that
//! thread. So the add-on tries the output first, the same way, and says why a play can't start: another program holds
//! the output for itself, or there is none. The output is asked for again at every play that needs a new player, so a
//! play after the listener picked another output in Windows finds that one.

use cpal::traits::{DeviceTrait, HostTrait};

use crate::protocol::FailReason;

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

/// Tries Windows' default output with a stream in its own format, which is dropped at once without being started, so no
/// sound comes out.
pub fn check_default() -> Result<(), OutputProblem> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or(OutputProblem::Missing)?;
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
    fn busy_and_missing_have_their_own_reasons() {
        assert_eq!(OutputProblem::Busy.reason(), Some(FailReason::OutputBusy));
        assert_eq!(OutputProblem::Missing.reason(), Some(FailReason::NoOutput));
        assert_eq!(OutputProblem::Other.reason(), None);
    }
}
