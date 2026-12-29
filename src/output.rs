//! Whether the system's default sound output takes a stream now, and on a Mac the output itself, which rests when
//! nothing plays.
//!
//! `librespot`'s `rodio` sink opens the output on the player's own thread and panics when it can't, which ends that
//! thread. So the add-on asks about the output first and says why a play can't start: another program holds the output
//! for itself, or there is none. The output is asked for again at every play that needs a new player, so a play after
//! the listener picked another output finds that one.

#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(not(target_os = "macos"))]
use cpal::traits::{DeviceTrait, HostTrait};
#[cfg(target_os = "macos")]
use librespot_playback::audio_backend::Sink;

use crate::protocol::FailReason;

#[cfg(any(target_os = "macos", test))]
pub use resting::RestingSink;

/// Why the default output can't be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputProblem {
    /// Another program holds the output for itself: Windows says `AUDCLNT_E_DEVICE_IN_USE`, and macOS names the program.
    Busy,
    /// The system has no output, or the one there went away.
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

    #[cfg(any(not(target_os = "macos"), test))]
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
#[cfg(not(target_os = "macos"))]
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

/// Asks macOS whether there is a default output and who holds it. Nothing is opened: a stream switches the device on, and
/// `cpal` never says that a device is held.
#[cfg(target_os = "macos")]
pub fn check_default() -> Result<(), OutputProblem> {
    use coreaudio::audio_unit::macos_helpers::{get_default_device_id, get_hogging_pid};
    // 0 is macOS' number for no device.
    let device = get_default_device_id(false).filter(|&device| device != 0);
    let holder = device.and_then(|device| get_hogging_pid(device).ok());
    judge(device.is_some(), holder, std::process::id())
}

/// What `check_default` says on a Mac. `holder` is the process that holds the device, -1 for a free one, and `own` this one.
#[cfg(any(target_os = "macos", test))]
fn judge(exists: bool, holder: Option<i32>, own: u32) -> Result<(), OutputProblem> {
    if !exists {
        return Err(OutputProblem::Missing);
    }
    match holder.and_then(|holder| u32::try_from(holder).ok()) {
        Some(holder) if holder != own => Err(OutputProblem::Busy),
        _ => Ok(()),
    }
}

/// How long the output stays open with nothing to play. macOS doesn't go to sleep while a program has an output open, so on a
/// Mac it can't stay open as it does on Windows. Long enough for the next song or a short pause, because opening a
/// wireless output can take a moment, and as long as Banana's own player waits.
#[cfg(target_os = "macos")]
pub const REST: Duration = Duration::from_secs(5);

/// Opens the default output for a [`RestingSink`] on a Mac, with `make`, which panics when it can't. `check` is
/// [`check_default`], or a stand-in in tests.
#[cfg(target_os = "macos")]
pub fn open_default(
    check: fn() -> Result<(), OutputProblem>,
    make: impl FnOnce() -> Box<dyn Sink>,
) -> Result<Box<dyn Sink>, OutputProblem> {
    check()?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(make)).map_err(|_| OutputProblem::Other)
}

#[cfg(any(target_os = "macos", test))]
mod resting {
    use std::{
        sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel},
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use librespot_playback::{
        audio_backend::{Sink, SinkError, SinkResult},
        convert::Converter,
        decoder::AudioPacket,
    };

    use super::OutputProblem;

    enum Order {
        Start,
        Write(AudioPacket),
        Stop,
    }

    type Reply = Sender<Result<(), OutputProblem>>;

    /// The output on a Mac. An open one keeps the Mac awake, also when it plays nothing, and `librespot` never closes
    /// its sink. So this one opens when a song starts and closes once nothing has played for a while.
    ///
    /// The output lives on a thread of its own, because it can't move to another one. That thread takes one order after
    /// the other, and the player waits for each answer. An order that comes while the output closes is done right after
    /// that, so none is lost. Position and volume are the player's, so they stay as they were.
    pub struct RestingSink {
        /// `None` only while this is dropped.
        orders: Option<Sender<(Order, Reply)>>,
        keeper: Option<JoinHandle<()>>,
        /// Which of the player's loads is at the output now.
        load: Box<dyn Fn() -> u64>,
        failed: Box<dyn Fn(u64, OutputProblem)>,
    }

    impl RestingSink {
        /// `open` opens the output, `rest` is how long it stays open with nothing to play, `load` counts the player's
        /// loads, and `failed` hears for which of them the output didn't open, and why.
        pub fn new(
            open: impl FnMut() -> Result<Box<dyn Sink>, OutputProblem> + Send + 'static,
            rest: Duration,
            load: impl Fn() -> u64 + 'static,
            failed: impl Fn(u64, OutputProblem) + 'static,
        ) -> Self {
            let (orders, taken) = channel();
            // Without a thread, `ask` finds nobody and the song fails.
            let keeper = thread::Builder::new()
                .name("output".into())
                .spawn(move || keep_output(&taken, open, rest))
                .ok();
            Self {
                orders: Some(orders),
                keeper,
                load: Box::new(load),
                failed: Box::new(failed),
            }
        }

        fn ask(&self, order: Order) -> Result<(), OutputProblem> {
            let (reply, answer) = channel();
            self.orders
                .as_ref()
                .and_then(|orders| orders.send((order, reply)).ok())
                .and_then(|()| answer.recv().ok())
                .unwrap_or(Err(OutputProblem::Other))
        }
    }

    impl Sink for RestingSink {
        /// Never an error, also when the output did not open. `librespot` would ask again right away: a second try that
        /// works plays a song Banana was told had failed, with nothing that can pause it, and a second one that fails
        /// ends the whole process. The write that follows fails instead, and that only pauses its player.
        fn start(&mut self) -> SinkResult<()> {
            let load = (self.load)();
            if let Err(problem) = self.ask(Order::Start) {
                (self.failed)(load, problem);
            }
            Ok(())
        }

        /// Never an error: `librespot` ends the whole process for one.
        fn stop(&mut self) -> SinkResult<()> {
            let _ = self.ask(Order::Stop);
            Ok(())
        }

        fn write(&mut self, packet: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            // Counting reads the player's events, so this also keeps them from piling up while songs follow each other.
            (self.load)();
            self.ask(Order::Write(packet))
                .map_err(|problem| SinkError::OnWrite(format!("{problem:?}")))
        }
    }

    impl Drop for RestingSink {
        /// The output is closed when this returns.
        fn drop(&mut self) {
            self.orders = None;
            if let Some(keeper) = self.keeper.take() {
                let _ = keeper.join();
            }
        }
    }

    /// The thread of a [`RestingSink`], until that is dropped.
    fn keep_output(
        orders: &Receiver<(Order, Reply)>,
        mut open: impl FnMut() -> Result<Box<dyn Sink>, OutputProblem>,
        rest: Duration,
    ) {
        // The sink plays 32-bit floats, which are never dithered, so it doesn't need the player's converter.
        let mut converter = Converter::new(None);
        let mut output: Option<Box<dyn Sink>> = None;
        // When an open output with nothing to play is closed.
        let mut close_at: Option<Instant> = None;
        loop {
            let next = match close_at {
                Some(at) => orders.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => orders.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            let (order, reply) = match next {
                Ok(next) => next,
                Err(RecvTimeoutError::Timeout) => {
                    output = None;
                    close_at = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let done = match (order, &mut output) {
                (Order::Start, None) => open().and_then(|mut sink| {
                    sink.start().map_err(|_| OutputProblem::Other)?;
                    output = Some(sink);
                    Ok(())
                }),
                (Order::Start, Some(sink)) => {
                    close_at = None;
                    let done = sink.start().map_err(|_| OutputProblem::Other);
                    if done.is_err() {
                        // The write that follows must fail, and an output nothing stops would never rest.
                        output = None;
                    }
                    done
                }
                (Order::Write(packet), Some(sink)) => sink
                    .write(packet, &mut converter)
                    .map_err(|_| OutputProblem::Other),
                (Order::Write(_), None) => Err(OutputProblem::Missing),
                (Order::Stop, Some(sink)) => {
                    let done = sink.stop().map_err(|_| OutputProblem::Other);
                    close_at = Some(Instant::now() + rest);
                    done
                }
                (Order::Stop, None) => Ok(()),
            };
            let _ = reply.send(done);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librespot_playback::{
        audio_backend::{Sink, SinkError, SinkResult},
        convert::Converter,
        decoder::AudioPacket,
    };
    use std::{
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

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

    #[test]
    fn a_mac_output_is_busy_when_another_program_holds_it_and_missing_when_there_is_none() {
        assert_eq!(judge(true, Some(700), 41), Err(OutputProblem::Busy));
        // Free, held by the add-on itself, or macOS doesn't say.
        assert_eq!(judge(true, Some(-1), 41), Ok(()));
        assert_eq!(judge(true, Some(41), 41), Ok(()));
        assert_eq!(judge(true, None, 41), Ok(()));
        assert_eq!(judge(false, None, 41), Err(OutputProblem::Missing));
    }

    /// What happened to the stand-in outputs, in order.
    type Log = Arc<Mutex<Vec<&'static str>>>;

    struct FakeOutput {
        log: Log,
        /// How long it takes to close.
        closes_in: Duration,
    }

    impl Sink for FakeOutput {
        fn start(&mut self) -> SinkResult<()> {
            self.log.lock().unwrap().push("start");
            Ok(())
        }
        fn stop(&mut self) -> SinkResult<()> {
            self.log.lock().unwrap().push("stop");
            Ok(())
        }
        fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            self.log.lock().unwrap().push("write");
            Ok(())
        }
    }

    impl Drop for FakeOutput {
        fn drop(&mut self) {
            self.log.lock().unwrap().push("closing");
            thread::sleep(self.closes_in);
            self.log.lock().unwrap().push("closed");
        }
    }

    fn resting(log: &Log, rest: Duration, closes_in: Duration) -> RestingSink {
        let log = Arc::clone(log);
        let open = move || {
            log.lock().unwrap().push("open");
            let log = Arc::clone(&log);
            Ok(Box::new(FakeOutput { log, closes_in }) as Box<dyn Sink>)
        };
        RestingSink::new(open, rest, || 1, |_, problem| panic!("{problem:?}"))
    }

    fn write(sink: &mut RestingSink) -> SinkResult<()> {
        sink.write(
            AudioPacket::Samples(vec![0.0; 2]),
            &mut Converter::new(None),
        )
    }

    fn wait_for(log: &Log, what: &str) {
        let until = Instant::now() + Duration::from_secs(10);
        while !log.lock().unwrap().contains(&what) {
            assert!(Instant::now() < until, "never {what}: {log:?}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    const LONG: Duration = Duration::from_secs(60);
    const SHORT: Duration = Duration::from_millis(40);

    #[test]
    fn a_resting_output_opens_for_a_song_and_closes_when_nothing_has_played_for_a_while() {
        let log = Log::default();
        let mut sink = resting(&log, SHORT, Duration::ZERO);
        thread::sleep(SHORT * 2);
        assert!(
            log.lock().unwrap().is_empty(),
            "opened with nothing to play"
        );
        sink.start().unwrap();
        write(&mut sink).unwrap();
        // While a song plays it stays open, also when no sound comes for longer than the rest.
        thread::sleep(SHORT * 3);
        write(&mut sink).unwrap();
        let stopped = Instant::now();
        sink.stop().unwrap();
        wait_for(&log, "closed");
        assert!(stopped.elapsed() >= SHORT, "closed too early");
        assert_eq!(
            *log.lock().unwrap(),
            [
                "open", "start", "write", "write", "stop", "closing", "closed"
            ]
        );
    }

    #[test]
    fn pauses_that_are_short_keep_one_output_and_the_last_one_closes_it() {
        let log = Log::default();
        let mut sink = resting(&log, Duration::from_millis(300), Duration::ZERO);
        for _ in 0..20 {
            sink.start().unwrap();
            write(&mut sink).unwrap();
            sink.stop().unwrap();
        }
        wait_for(&log, "closed");
        let log = log.lock().unwrap();
        let count = |what| log.iter().filter(|&&one| one == what).count();
        assert_eq!((count("open"), count("write"), count("closed")), (1, 20, 1));
    }

    #[test]
    fn a_song_that_goes_on_before_the_rest_is_over_keeps_its_output() {
        let rest = Duration::from_millis(250);
        let log = Log::default();
        let mut sink = resting(&log, rest, Duration::ZERO);
        sink.start().unwrap();
        sink.stop().unwrap();
        sink.start().unwrap();
        thread::sleep(rest * 2);
        write(&mut sink).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            ["open", "start", "stop", "start", "write"]
        );
    }

    #[test]
    fn a_song_that_starts_while_the_output_closes_gets_a_new_one() {
        let log = Log::default();
        let mut sink = resting(&log, Duration::ZERO, Duration::from_millis(100));
        sink.start().unwrap();
        sink.stop().unwrap();
        wait_for(&log, "closing");
        sink.start().unwrap();
        write(&mut sink).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            [
                "open", "start", "stop", "closing", "closed", "open", "start", "write"
            ]
        );
    }

    #[test]
    fn a_resting_output_is_closed_once_its_player_is_gone() {
        let log = Log::default();
        let mut sink = resting(&log, LONG, Duration::from_millis(50));
        sink.start().unwrap();
        sink.stop().unwrap();
        drop(sink);
        assert_eq!(log.lock().unwrap().last(), Some(&"closed"));
    }

    #[test]
    fn an_open_output_that_does_not_start_again_is_closed() {
        struct Once(Log);
        impl Sink for Once {
            fn start(&mut self) -> SinkResult<()> {
                let mut log = self.0.lock().unwrap();
                log.push("start");
                if log.len() > 1 {
                    return Err(SinkError::ConnectionRefused("gone".into()));
                }
                Ok(())
            }
            fn stop(&mut self) -> SinkResult<()> {
                self.0.lock().unwrap().push("stop");
                Ok(())
            }
            fn write(&mut self, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
                Ok(())
            }
        }
        impl Drop for Once {
            fn drop(&mut self) {
                self.0.lock().unwrap().push("closed");
            }
        }
        let log = Log::default();
        let outputs = Arc::clone(&log);
        let open = move || Ok(Box::new(Once(Arc::clone(&outputs))) as Box<dyn Sink>);
        let said = Arc::new(Mutex::new(0));
        let heard = Arc::clone(&said);
        let mut sink = RestingSink::new(open, LONG, || 1, move |_, _| *heard.lock().unwrap() += 1);
        sink.start().unwrap();
        sink.stop().unwrap();
        sink.start().unwrap();
        assert_eq!(*log.lock().unwrap(), ["start", "stop", "start", "closed"]);
        assert_eq!(*said.lock().unwrap(), 1);
        assert!(write(&mut sink).is_err());
    }

    #[test]
    fn an_output_that_was_taken_while_it_rested_fails_the_song_and_never_ends_the_player() {
        let said = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&said);
        let mut sink = RestingSink::new(
            || Err(OutputProblem::Busy),
            LONG,
            || 1,
            move |load, problem| heard.lock().unwrap().push((load, problem)),
        );
        // `librespot` can end the process for an error here.
        assert!(sink.start().is_ok());
        assert_eq!(*said.lock().unwrap(), [(1, OutputProblem::Busy)]);
        assert!(write(&mut sink).is_err());
        // And for one here.
        assert!(sink.stop().is_ok());
    }
}
