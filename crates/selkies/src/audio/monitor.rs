/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Stereo PCM for a TV that outlives the browser's Opus capture.
//!
//! The sound server mixes and resamples the playback monitor directly at the
//! receiver's rate. Never accept the default recording source or a microphone.
//! The recording thread owns its connection and pumps it in bounded steps.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::{Context, State as ContextState};
use libpulse_binding::def::BufferAttr;
use libpulse_binding::mainloop::standard::Mainloop;
use libpulse_binding::operation::State as OpState;
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::{FlagSet, PeekResult, State, Stream};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::pulse::{open, pump};
use super::{DEFAULT_CAPTURE_SINK, VIRTUAL_MIC_SINK};

/// AirPlay's stereo ALAC input rate.
pub(crate) const RATE: u32 = 44_100;
const BLOCK: usize = 352;
const TIMEOUT: Duration = Duration::from_secs(3);

/// Only a playback monitor named by the operator may supply the TV.
pub(crate) fn sink(enabled: bool, device: &str) -> Option<String> {
    let sink = match device.trim() {
        "" => DEFAULT_CAPTURE_SINK,
        name => name.strip_suffix(".monitor")?,
    };
    (enabled && !sink.is_empty() && sink != VIRTUAL_MIC_SINK && !sink.contains('\0'))
        .then(|| sink.to_owned())
}

/// Stop on drop, including a cancelled connection or a stream replaced on resize.
pub(crate) fn start(sink: &str, write: impl FnMut(&[i16]) + Send + 'static) -> DropGuard {
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    let name = sink.to_owned();
    tokio::task::spawn_blocking(move || {
        if let Err(reason) = capture(&name, &cancel, write)
            && !cancel.is_cancelled()
        {
            log::warn!(target: "airplay", "Continuing without system sound: {reason}");
        }
    });
    guard
}

/// Verify the monitor against the sink itself before opening a recording stream.
fn monitor_index(ml: &mut Mainloop, ctx: &mut Context, sink: &str) -> Result<u32, &'static str> {
    let index = Rc::new(Cell::new(None));
    let found = index.clone();
    let source = format!("{sink}.monitor");
    let op = ctx.introspect().get_sink_info_by_name(sink, move |result| {
        if let ListResult::Item(info) = result
            && info.monitor_source_name.as_deref() == Some(source.as_str())
        {
            found.set(Some(info.monitor_source));
        }
    });
    let deadline = Instant::now() + TIMEOUT;
    while op.get_state() == OpState::Running {
        if ctx.get_state() != ContextState::Ready || Instant::now() >= deadline || !pump(ml, 20_000)
        {
            ctx.disconnect();
            return Err("cannot verify playback monitor");
        }
    }
    index.get().ok_or("playback monitor not found")
}

/// Each fragment contains whole interleaved stereo frames. Fill a hole with
/// silence so that the writer's sample clock stays on the video timeline.
fn deliver(fragment: PeekResult<'_>, write: &mut impl FnMut(&[i16])) -> Result<(), &'static str> {
    let mut pcm = [0i16; BLOCK * 2];
    let (data, bytes) = match fragment {
        PeekResult::Empty => return Ok(()),
        PeekResult::Hole(len) => (None, len),
        PeekResult::Data(buf) => (Some(buf), buf.len()),
    };
    if !bytes.is_multiple_of(4) || bytes > MAX_BYTES as usize {
        return Err("invalid stereo fragment");
    }
    for start in (0..bytes).step_by(BLOCK * 4) {
        let n = (bytes - start).min(BLOCK * 4);
        if let Some(buf) = data {
            let (pairs, _) = buf[start..start + n].as_chunks::<2>();
            for (dst, &pair) in pcm.iter_mut().zip(pairs) {
                *dst = i16::from_le_bytes(pair);
            }
        }
        write(&pcm[..n / 2]);
    }
    Ok(())
}

/// Bound stale audio at the sound server to 100 ms.
const MAX_BYTES: u32 = RATE * 4 / 10;

/// Bind to one verified monitor for the lifetime of the TV stream. Even a
/// sound server that ignores DONT_MOVE must keep reporting the same source.
fn capture(
    sink: &str,
    cancel: &CancellationToken,
    mut write: impl FnMut(&[i16]),
) -> Result<(), &'static str> {
    let (mut ml, mut ctx) =
        open("Selkies AirPlay", TIMEOUT).map_err(|_| "sound server unavailable")?;
    let index = monitor_index(&mut ml, &mut ctx, sink)?;
    if cancel.is_cancelled() {
        return Ok(());
    }
    let spec = Spec {
        format: Format::S16le,
        channels: 2,
        rate: RATE,
    };
    let mut stream = Stream::new(&mut ctx, "System audio", &spec, None)
        .ok_or("cannot create recording stream")?;
    let attr = BufferAttr {
        maxlength: MAX_BYTES,
        fragsize: 352 * 4,
        ..BufferAttr::default()
    };
    let source = format!("{sink}.monitor");
    stream
        .connect_record(
            Some(&source),
            Some(&attr),
            FlagSet::DONT_MOVE | FlagSet::ADJUST_LATENCY,
        )
        .map_err(|_| "cannot open playback monitor")?;
    let deadline = Instant::now() + TIMEOUT;
    while !cancel.is_cancelled() {
        if !pump(&mut ml, 20_000) || ctx.get_state() != ContextState::Ready {
            return Err("lost sound server");
        }
        match stream.get_state() {
            State::Creating if Instant::now() < deadline => continue,
            State::Ready => {}
            _ => return Err("playback monitor unavailable"),
        }
        if stream.get_device_index() != Some(index)
            || stream.get_device_name().as_deref() != Some(&source)
        {
            return Err("recording source changed");
        }
        while !cancel.is_cancelled() && stream.readable_size().is_some_and(|size| size > 0) {
            let fragment = stream.peek().map_err(|_| "monitor read failed")?;
            if matches!(fragment, PeekResult::Empty) {
                break;
            }
            deliver(fragment, &mut write)?;
            stream.discard().map_err(|_| "monitor read failed")?;
        }
    }
    let _ = stream.disconnect();
    ctx.disconnect();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_named_playback_monitor_is_eligible_for_tv_audio() {
        for device in [
            "input.monitor",
            "input",
            "output.SelkiesVirtualMic",
            "@DEFAULT_SOURCE@",
            "mic",
            "bad\0.monitor",
            ".monitor",
        ] {
            assert!(sink(true, device).is_none());
        }
        assert!(sink(false, "output.monitor").is_none());
        assert_eq!(sink(true, "").as_deref(), Some("output"));
        assert_eq!(sink(true, "desktop.monitor").as_deref(), Some("desktop"));
    }

    #[test]
    fn stereo_keeps_channel_order_and_fills_gaps_without_replaying_samples() {
        let mut got = Vec::new();
        let mut out = |pcm: &[i16]| got.extend_from_slice(pcm);
        deliver(
            PeekResult::Data(&[1, 0, 0, 128, 255, 127, 255, 255]),
            &mut out,
        )
        .unwrap();
        deliver(PeekResult::Hole(4), &mut out).unwrap();
        assert!(deliver(PeekResult::Data(&[1, 2]), &mut out).is_err());
        assert!(deliver(PeekResult::Hole(usize::MAX - 3), &mut out).is_err());
        assert_eq!(got, [1, i16::MIN, i16::MAX, -1, 0, 0]);
        let mut lengths = Vec::new();
        deliver(PeekResult::Data(&[1; BLOCK * 4 + 8]), &mut |pcm| {
            lengths.push(pcm.len())
        })
        .unwrap();
        assert_eq!(lengths, [BLOCK * 2, 4]);
    }

    #[test]
    #[ignore = "needs an isolated stereo_probe sink at 44100 Hz playing opposite left/right signals"]
    fn records_both_channels_from_the_named_monitor_and_stops() {
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut samples = 0;
        capture("stereo_probe", &cancel, |pcm| {
            assert!(
                Instant::now() < deadline,
                "test signal did not reach the monitor"
            );
            let (frames, _) = pcm.as_chunks::<2>();
            samples += frames.iter().filter(|p| p[0] > 100 && p[1] < -100).count();
            if samples >= 4410 {
                cancel.cancel();
            }
        })
        .unwrap();
        assert!(samples >= 4410);
    }
}
