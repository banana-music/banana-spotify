# Changed copies of published crates

## cpal 0.16.0

Source: <https://crates.io/crates/cpal/0.16.0> (Apache-2.0, `cpal/LICENSE`).

One change, in `src/host/wasapi/stream.rs`, `boost_current_thread_priority`: the release passes `GetCurrentThreadId()` to `SetThreadPriority` as if it were a handle. A normal process only gets an error back. An AppContainer process, which is how Banana runs the add-on, has strict handle checks and is ended with `0xC0000008` when the sound thread starts. The copy uses `GetCurrentThread()`, as newer cpal releases do.

Also removed: the `[[example]]` entries and the files that are not needed to build.

Remove this copy once librespot and rodio use a cpal release that has the fix.
