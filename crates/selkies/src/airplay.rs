/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A controller can mirror the primary capture to a configured AirPlay receiver.
//!
//! The TV subscribes to the same bounded pixelflux broadcast as a browser. Its own
//! cursor through that channel can lag without slowing down the display. A gap
//! invalidates predictions only for the TV, so it waits for an IDR to resume.
//! The wire header describes the encoded pixels even on a scaled Wayland output.
//! A pairing challenge belongs to one page. Once the receiver is streaming,
//! the mirror itself consumes the primary display until it stops. Its grant
//! remains subject to the original controller's token and input authority.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use pixelflux::encoders::codec::{Codec, FRAME_KEY, VIDEO_HEADER_LEN, WIRE_VIDEO};
use serde_json::{Value as Json, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tvpipe::{Event, H264, Options, Pairing, PairingState, SessionState, Storage, Stream, Written};

use crate::audio::monitor;
use crate::ws::host::{CaptureHandle, Tokens};

/// A detached mirror grants no input. Revoking the initiating controller's
/// token or assigning input to someone else also withdraws the video grant.
pub(crate) fn authorized(tokens: &dyn Tokens, token: Option<&str>) -> bool {
    if !tokens.is_secure() {
        return true;
    }
    token.is_some_and(|t| {
        tokens
            .lookup(t)
            .is_some_and(|entry| entry.role == "controller")
            && tokens.active_mk_token().is_none_or(|mk| mk == t)
    })
}

/// Only numeric indices cross the page-to-server boundary. The operator controls
/// the destinations even when a client edits its copy of the menu.
struct Target {
    label: String,
    address: SocketAddrV4,
}

/// A verified tvpipe store for one configured endpoint. The address, never
/// the display label or an index supplied by a page, determines the file.
/// A pairing attempt works on a private copy until the TV has verified it.
#[derive(Clone)]
struct ReceiverPairing {
    file: PathBuf,
    storage: Storage,
    known: bool,
}

impl ReceiverPairing {
    fn open(address: SocketAddrV4) -> io::Result<Self> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(".local/state"))
            })
            .ok_or_else(|| io::Error::other("no private state directory"))?;
        Self::load(&state.join("selkies/airplay"), address)
    }

    /// Reject shared storage and symlinks. Never treat a read error as a
    /// request to replace an existing identity.
    fn load(dir: &Path, address: SocketAddrV4) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let private = |m: &fs::Metadata| {
            m.uid() == nix::unistd::Uid::effective().as_raw() && m.mode() & 0o077 == 0
        };
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || !private(&meta) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let file = dir.join(format!("{}-{}.pairing", address.ip(), address.port()));
        let mut reader = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    file,
                    storage: Storage::memory(),
                    known: false,
                });
            }
            Err(e) => return Err(e),
        };
        let meta = reader.metadata()?;
        if !meta.is_file() || !private(&meta) || meta.len() == 0 || meta.len() > 1024 * 1024 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut text = String::new();
        reader.read_to_string(&mut text)?;
        let storage = Storage::memory_from(&text).map_err(|_| io::ErrorKind::InvalidData)?;
        Ok(Self {
            file,
            storage,
            known: true,
        })
    }

    /// Only a completed pair-verify replaces the file. The library exports
    /// its controller identity and receiver record, never the entered PIN.
    fn save(&self) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.file.parent().unwrap())?;
        tmp.write_all(self.storage.export().as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.file)?;
        Ok(())
    }
}

/// The pending PIN sender exists only while a challenge is on the TV.
struct Session {
    owner: String,
    target: usize,
    live: bool,
    audio: bool,
    cancel: CancellationToken,
    answer: Option<oneshot::Sender<String>>,
}

/// One mirror per service. Only a confirmed stream is visible to other controllers.
pub(crate) struct AirPlay {
    targets: Vec<Target>,
    sink: Option<String>,
    session: Mutex<Option<Session>>,
    changed: Box<dyn Fn(Json) + Send + Sync>,
}

/// Before streaming the page must own the display. Once live, the service
/// checks the grant and the same capture without keeping the socket alive.
type Source = Box<dyn Fn(bool) -> Option<Arc<dyn CaptureHandle>> + Send + Sync>;

/// Status replies use the requesting socket or peer's private control channel.
type Reply = Arc<dyn Fn(Json) + Send + Sync>;

impl AirPlay {
    /// Release the settings read guard before the service builds its other
    /// fields. A queued settings writer can block even a second read.
    pub(crate) fn configured(changed: impl Fn(Json) + Send + Sync + 'static) -> Arc<Self> {
        let settings = crate::settings::settings();
        let sink = monitor::sink(settings.audio_enabled().on, settings.audio_device_name());
        Self::new(settings.airplay_targets(), sink, changed)
    }

    fn new(
        spec: &str,
        sink: Option<String>,
        changed: impl Fn(Json) + Send + Sync + 'static,
    ) -> Arc<Self> {
        let targets = spec
            .split(',')
            .filter_map(|entry| {
                let (label, ip) = entry.split_once('=')?;
                let label = label.trim();
                let ip = ip.trim();
                let address = ip.parse::<SocketAddrV4>().ok().or_else(|| {
                    ip.parse::<Ipv4Addr>()
                        .ok()
                        .map(|ip| SocketAddrV4::new(ip, 7000))
                })?;
                (address.ip().is_private()
                    && address.port() != 0
                    && !label.is_empty()
                    && label.len() <= 80)
                    .then(|| Target {
                        label: label.to_owned(),
                        address,
                    })
            })
            .collect::<Vec<_>>();
        if !spec.is_empty() && targets.len() != spec.split(',').count() {
            log::warn!(target: "airplay", "Ignored invalid AirPlay targets. Use label=private-IPv4.");
        }
        Arc::new(Self {
            targets,
            sink,
            session: Mutex::new(None),
            changed: Box::new(changed),
        })
    }

    pub(crate) fn menu(&self) -> Option<Json> {
        if self.targets.is_empty() {
            return None;
        }
        let labels: Vec<_> = self.targets.iter().map(|t| t.label.as_str()).collect();
        if let Some(s) = self.session.lock().as_ref().filter(|s| s.live) {
            return Some(
                json!({"state":"streaming", "targets":labels, "active":self.targets[s.target].label,"audio":s.audio}),
            );
        }
        Some(json!({"state":"idle", "targets":labels, "audio":self.sink.is_some()}))
    }

    /// The display teardown waits on the receiver, even after its last page left.
    pub(crate) fn consumer(&self) -> Option<CancellationToken> {
        self.session
            .lock()
            .as_ref()
            .filter(|s| s.live && !s.cancel.is_cancelled())
            .map(|s| s.cancel.clone())
    }

    /// Only a receiver that reached Streaming can outlive the requesting page.
    fn streaming(&self) -> bool {
        {
            let mut slot = self.session.lock();
            let Some(s) = slot
                .as_mut()
                .filter(|s| !s.cancel.is_cancelled() && !s.live)
            else {
                return false;
            };
            s.live = true;
        }
        if let Some(menu) = self.menu() {
            (self.changed)(menu);
        }
        true
    }

    /// Advertise sound only once audio frames actually flow. A silent
    /// fallback still leaves the video and Stop control available.
    fn audio_changed(&self, active: bool) {
        {
            let mut slot = self.session.lock();
            let Some(s) = slot.as_mut().filter(|s| s.live && s.audio != active) else {
                return;
            };
            s.audio = active;
        }
        if let Some(menu) = self.menu() {
            (self.changed)(menu);
        }
    }

    /// Cancel an unfinished request, including its private PIN channel.
    pub(crate) fn disconnected(&self, owner: &str) {
        if let Some(s) = self
            .session
            .lock()
            .as_mut()
            .filter(|s| !s.live && s.owner == owner)
        {
            s.cancel.cancel();
            s.answer.take();
        }
    }

    pub(crate) fn shutdown(&self) {
        if let Some(s) = self.session.lock().as_ref() {
            s.cancel.cancel();
        }
    }

    /// Wake deferred display cleanup on every exit, including a TV-side stop.
    fn finished(&self, status: &str, reply: Option<Reply>) {
        let Some(s) = self.session.lock().take() else {
            return;
        };
        let stopped = s.cancel.is_cancelled();
        s.cancel.cancel();
        if s.live {
            if let Some(menu) = self.menu() {
                (self.changed)(menu);
            }
        } else if let Some(reply) = reply {
            reply(json!({"state": if stopped { "idle" } else { status }}));
        }
    }

    /// The transport checks full control. Only the requesting page can stop a
    /// pending pair. A returning controller can stop an established mirror.
    pub(crate) fn command(
        self: &Arc<Self>,
        owner: &str,
        action: &str,
        current: Source,
        reply: Reply,
    ) {
        if action == "stop" {
            if let Some(s) = self
                .session
                .lock()
                .as_ref()
                .filter(|s| s.live || s.owner == owner)
            {
                s.cancel.cancel();
            }
            return;
        }
        if let Some(pin) = action.strip_prefix("pin,") {
            if current(false).is_some()
                && (4..=8).contains(&pin.len())
                && pin.bytes().all(|c| c.is_ascii_digit())
                && let Some(s) = self.session.lock().as_mut().filter(|s| s.owner == owner)
                && let Some(answer) = s.answer.take()
            {
                reply(json!({"state":"connecting"}));
                let _ = answer.send(pin.to_owned());
            }
            return;
        }
        let Some((index, target)) = action
            .strip_prefix("start,")
            .and_then(|i| i.parse::<usize>().ok())
            .and_then(|i| self.targets.get(i).map(|t| (i, t)))
        else {
            return;
        };
        let Some(source) = current(false) else {
            reply(json!({"state":"unavailable"}));
            return;
        };
        let mut slot = self.session.lock();
        if let Some(active) = &*slot {
            if active.live {
                drop(slot);
                if let Some(menu) = self.menu() {
                    reply(menu);
                }
            } else if active.owner != owner {
                reply(json!({"state":"busy"}));
            }
            return;
        }
        let cancel = CancellationToken::new();
        *slot = Some(Session {
            owner: owner.to_owned(),
            target: index,
            live: false,
            audio: false,
            cancel: cancel.clone(),
            answer: None,
        });
        let (output, address) = (self.clone(), target.address);
        reply(json!({"state":"connecting", "active":target.label}));
        tokio::spawn(async move {
            let mut private = Some(reply);
            let status = output
                .run(source, current, address, &mut private, &cancel)
                .await;
            output.finished(status, private);
        });
    }

    /// Ask explicitly before opening the stream. Some receivers back off if
    /// the first request is an unpaired stream. Dropping the challenge cancels
    /// the library's pairing thread, even while the user is reading the code.
    async fn pair(
        &self,
        address: SocketAddrV4,
        options: &Options,
        reply: &Reply,
    ) -> Result<(), &'static str> {
        let pairing = Pairing::start(&address.to_string(), options).map_err(|_| "failed")?;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut submitted = false;
        loop {
            tick.tick().await;
            match pairing.state() {
                PairingState::Connecting => {}
                PairingState::Done(_) => return Ok(()),
                PairingState::NeedPin(req) if !req.password => {
                    if submitted {
                        continue;
                    }
                    let (tx, rx) = oneshot::channel();
                    {
                        let mut slot = self.session.lock();
                        let session = slot
                            .as_mut()
                            .filter(|s| !s.cancel.is_cancelled())
                            .ok_or("idle")?;
                        session.answer = Some(tx);
                        reply(json!({"state":"pin"}));
                    }
                    let code = rx.await.map_err(|_| "idle")?;
                    pairing.submit_pin(&code).map_err(|_| "failed")?;
                    submitted = true;
                }
                _ => return Err("failed"),
            }
        }
    }

    /// Probe before contacting a TV. Only a fresh subscription opened after
    /// pairing is allowed to deliver pictures. The original grant is checked throughout.
    async fn run(
        &self,
        source: Arc<dyn CaptureHandle>,
        current: Source,
        address: SocketAddrV4,
        private: &mut Option<Reply>,
        cancel: &CancellationToken,
    ) -> &'static str {
        let permitted = || {
            current(self.consumer().is_some()).is_some_and(|c| Arc::ptr_eq(&c, &source))
                && source.is_capturing()
        };
        let guard = async {
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            loop {
                tick.tick().await;
                if !permitted() {
                    return "unavailable";
                }
            }
        };
        tokio::pin!(guard);
        let mut saved = tokio::select! {
            biased;
            _ = cancel.cancelled() => return "idle",
            state = &mut guard => return state,
            record = tokio::task::spawn_blocking(move || ReceiverPairing::open(address)) => {
                let Ok(Ok(saved)) = record else {
                    log::warn!(target: "airplay", "Cannot read private AirPlay state");
                    return "failed";
                };
                saved
            }
        };
        let mut ask = !saved.known;
        let mut paired_here = false;
        loop {
            let prepare = async {
                let size = tokio::time::timeout(Duration::from_secs(5), probe(source.clone()))
                    .await
                    .map_err(|_| "unavailable")??;
                let options = Options::new()
                    .to(format!("airplay:{address}"))
                    .storage(saved.storage.clone())
                    .reconnect(Duration::ZERO)
                    .h264(size.0, size.1, 60);
                let options = if self.sink.is_some() {
                    options.audio(monitor::RATE, 2)
                } else {
                    options.no_audio()
                };
                if ask {
                    tokio::time::timeout(
                        Duration::from_secs(90),
                        self.pair(address, &options, private.as_ref().ok_or("unavailable")?),
                    )
                    .await
                    .map_err(|_| "failed")??;
                    let record = saved.clone();
                    if !matches!(
                        tokio::task::spawn_blocking(move || record.save()).await,
                        Ok(Ok(()))
                    ) {
                        log::warn!(target: "airplay", "Cannot save private AirPlay state");
                        return Err("failed");
                    }
                }
                Ok((size, options))
            };
            let (size, options) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return "idle",
                state = &mut guard => return state,
                ready = prepare => match ready {
                    Ok(pair) => pair,
                    Err(state) => return state,
                }
            };
            paired_here |= ask;
            let Ok(mut stream) = Stream::start(options) else {
                return "failed";
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => "idle",
                state = &mut guard => state,
                state = forward(self, source.as_ref(), &mut stream, size, || {
                    if !permitted() {
                        cancel.cancel();
                    } else if self.streaming() {
                        // Release the initiating socket or WebRTC writer even on a long mirror.
                        private.take();
                    }
                }) => state,
            };
            if result == "changed" {
                self.audio_changed(false);
            }
            let _ = tokio::task::spawn_blocking(move || stream.stop()).await;
            match result {
                // tvpipe's H.264 input requires a new stream for a new SPS.
                // Keep the pairing, recheck control, and probe the new size.
                "changed" => ask = false,
                "pairing-required" if !paired_here && private.is_some() => {
                    // A reset TV must verify a new identity before replacing the old one.
                    saved.storage = Storage::memory();
                    ask = true;
                }
                "pairing-required" => return "failed",
                state => return state,
            }
            if cancel.is_cancelled() || !permitted() {
                return "idle";
            }
            if let Some(reply) = private.as_ref() {
                reply(json!({"state":"connecting"}));
            }
        }
    }
}

/// A full Annex B access unit borrowed from the shared encoder buffer.
struct Picture<'a> {
    size: (u32, u32),
    key: bool,
    data: &'a [u8],
}

fn picture(bytes: &[u8]) -> Result<Picture<'_>, &'static str> {
    if bytes.len() <= VIDEO_HEADER_LEN
        || bytes[0] != WIRE_VIDEO
        || bytes[1] >> 4 != Codec::H264.wire_id()
        || bytes[4..6] != [0, 0]
    {
        return Err("format");
    }
    let field = |i: usize| u32::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
    let size = (field(6), field(8));
    if size.0 == 0 || size.1 == 0 {
        return Err("format");
    }
    Ok(Picture {
        size,
        key: bytes[1] & 15 == FRAME_KEY,
        data: &bytes[VIDEO_HEADER_LEN..],
    })
}

async fn probe(source: Arc<dyn CaptureHandle>) -> Result<(u32, u32), &'static str> {
    if !source.is_capturing() {
        return Err("unavailable");
    }
    let mut rx = source.subscribe();
    source.request_idr_frame();
    let batch = rx.recv().await.map_err(|_| "unavailable")?;
    let [frame] = batch.frames.as_slice() else {
        return Err("format");
    };
    let p = picture(frame.as_bytes())?;
    let info = tokio::task::spawn_blocking(move || source.stream_info())
        .await
        .ok()
        .flatten()
        .ok_or("unavailable")?
        .info;
    if info.codec != "h264" || info.fullcolor || info.bit_depth != 8 || info.stripes != 1 {
        return Err("format");
    }
    Ok(p.size)
}

/// Only an explicit refusal of the pairing warrants a PIN challenge.
/// A sleeping or unreachable receiver keeps its verified record.
fn pairing_required(event: &Event) -> bool {
    let code = match event {
        Event::Error(e) => &e.code,
        Event::Receiver(r) => &r.code,
        _ => return false,
    };
    code.as_deref() == Some("pairing-required")
}

/// Connected opens the library input. Started may arrive only after the first IDR.
/// Discard deltas across a gap and leave the browser's bitrate and references alone.
async fn forward(
    output: &AirPlay,
    source: &dyn CaptureHandle,
    stream: &mut Stream,
    size: (u32, u32),
    streaming: impl FnOnce(),
) -> &'static str {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut started = Some(streaming);
    loop {
        tick.tick().await;
        let events = stream.poll_events();
        if events.iter().any(pairing_required) {
            return "pairing-required";
        }
        if stream.state() == SessionState::Ended || stream.elapsed() > Duration::from_secs(20) {
            return "failed";
        }
        if events.iter().any(|e| matches!(e, Event::Connected(_))) {
            break;
        }
    }
    let mut sound = None;
    let mut last_audio = None;
    let mut frames = 0;
    let mut rx = source.subscribe();
    let mut need_idr = true;
    source.request_idr_frame();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                for event in stream.poll_events() {
                    if let Event::Stats(stats) = event && stats.audio_frames > frames {
                        if frames == 0 {
                            log::info!(target: "airplay", "AirPlay stereo at {} Hz, {} audio frames sent.", monitor::RATE, stats.audio_frames);
                        }
                        frames = stats.audio_frames;
                        last_audio = Some(tokio::time::Instant::now());
                    }
                }
                if stream.state() == SessionState::Ended { return if started.is_none() { "idle" } else { "failed" }; }
                if stream.state() == SessionState::Streaming && let Some(start) = started.take() {
                    start();
                    if let Some(sink) = output.sink.as_deref()
                        && stream.started().is_some_and(|plan| !plan.audio.is_empty())
                    {
                        let writer = stream.audio_writer();
                        sound = Some(monitor::start(sink, move |pcm| writer.write(pcm)));
                    }
                }
                if sound.is_some() {
                    output.audio_changed(last_audio.is_some_and(|t| t.elapsed() < Duration::from_secs(3)));
                }
                if started.is_some() && stream.elapsed() > Duration::from_secs(30) { return "failed"; }
                if stream.take_keyframe_request() {
                    need_idr = true;
                    source.request_idr_frame();
                }
            }
            batch = rx.recv() => {
                let batch = match batch {
                    Ok(batch) => batch,
                    Err(RecvError::Closed) => return "unavailable",
                    Err(RecvError::Lagged(_)) => {
                        rx = source.subscribe();
                        need_idr = true;
                        source.request_idr_frame();
                        continue;
                    }
                };
                let [frame] = batch.frames.as_slice() else { return "format" };
                let Ok(p) = picture(frame.as_bytes()) else { return "format" };
                if p.size != size { return "changed"; }
                if need_idr && !p.key { continue; }
                match stream.write_h264(p.data, H264::new(stream.elapsed(), p.key, true)) {
                    Ok(Written::Queued) => need_idr = false,
                    Ok(Written::Dropped) => {
                        need_idr = true;
                        source.request_idr_frame();
                    }
                    _ => return "failed",
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::testkit::FakeCapture;
    use pixelflux::encoders::codec::push_video_header;
    use pixelflux::sink::Reference;

    impl AirPlay {
        /// Stand in for a TV reaching Streaming without opening a network connection.
        pub(crate) fn test_mirror(&self, owner: &str) -> CancellationToken {
            let cancel = CancellationToken::new();
            *self.session.lock() = Some(Session {
                owner: owner.to_owned(),
                target: 0,
                live: false,
                audio: false,
                cancel: cancel.clone(),
                answer: None,
            });
            assert!(self.streaming());
            cancel
        }
    }

    #[test]
    fn only_a_live_mirror_survives_departure_and_returns_in_the_menu() {
        let changes = Arc::new(Mutex::new(Vec::new()));
        let received = changes.clone();
        let output = AirPlay::new("Room=192.168.1.2", Some("output".into()), move |menu| {
            received.lock().push(menu)
        });
        let grant = output.test_mirror("original");
        output.disconnected("original");
        assert!(!grant.is_cancelled());
        let streaming =
            json!({"state":"streaming", "targets":["Room"], "active":"Room", "audio":false});
        assert_eq!(output.menu().unwrap(), streaming);
        output.audio_changed(true);
        output.audio_changed(true);
        let audible = output.menu().unwrap();
        assert_eq!(audible["audio"], true);
        assert!(output.consumer().is_some());
        let reply: Reply = Arc::new(|_| panic!("no private reply to a departed page"));
        output.command("returning", "stop", Box::new(|_| None), reply);
        assert!(grant.is_cancelled());
        output.finished("idle", None);
        let idle = json!({"state":"idle", "targets":["Room"], "audio":true});
        assert_eq!(output.menu().unwrap(), idle);
        assert_eq!(*changes.lock(), vec![streaming, audible, idle]);
        let (tx, mut rx) = oneshot::channel();
        let pending = CancellationToken::new();
        *output.session.lock() = Some(Session {
            owner: "pending".into(),
            target: 0,
            live: false,
            audio: false,
            cancel: pending.clone(),
            answer: Some(tx),
        });
        output.disconnected("pending");
        assert!(!output.streaming());
        assert!(pending.is_cancelled());
        assert!(output.consumer().is_none());
        assert_eq!(output.menu().unwrap()["state"], "idle");
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    }

    #[test]
    fn the_original_controller_must_still_be_authorized_after_departure() {
        use crate::ws::host::TokenEntry;
        use crate::ws::testkit::FakeTokens;
        let tokens = FakeTokens::default();
        assert!(authorized(&tokens, None));
        *tokens.table.lock() = Some(vec![(
            "a".into(),
            TokenEntry {
                role: "controller".into(),
                slot: Json::Null,
            },
        )]);
        assert!(authorized(&tokens, Some("a")));
        assert!(!authorized(&tokens, None));
        *tokens.mk.lock() = Some("b".into());
        assert!(!authorized(&tokens, Some("a")));
        *tokens.mk.lock() = None;
        tokens.table.lock().as_mut().unwrap()[0].1.role = "viewer".into();
        assert!(!authorized(&tokens, Some("a")));
        *tokens.table.lock() = Some(vec![]);
        assert!(!authorized(&tokens, Some("a")));
    }

    #[test]
    fn only_a_saved_pairing_survives_reopening_the_same_receiver() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("airplay");
        let tv: SocketAddrV4 = "192.168.10.2:7000".parse().unwrap();
        let first = ReceiverPairing::load(&dir, tv).unwrap();
        assert!(!first.known);
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        // Use the public storage API to exercise export without a TV or secrets.
        first.storage.set_tv_lag("Room", Some(12)).unwrap();
        assert!(!ReceiverPairing::load(&dir, tv).unwrap().known);
        first.save().unwrap();
        assert_eq!(first.file.metadata().unwrap().mode() & 0o777, 0o600);
        drop(first);

        let next = ReceiverPairing::load(&dir, tv).unwrap();
        assert!(next.known);
        assert_eq!(next.storage.tv_lags().unwrap()["Room"], 12);
        for other in ["192.168.10.3:7000", "192.168.10.2:7001"] {
            assert!(
                !ReceiverPairing::load(&dir, other.parse().unwrap())
                    .unwrap()
                    .known
            );
        }
        next.storage.set_tv_lag("Room", Some(25)).unwrap();
        let reload = || {
            ReceiverPairing::load(&dir, tv)
                .unwrap()
                .storage
                .tv_lags()
                .unwrap()["Room"]
        };
        assert_eq!(
            reload(),
            12,
            "an abandoned challenge keeps the verified record"
        );
        next.save().unwrap();
        assert_eq!(reload(), 25);
    }

    #[test]
    fn shared_or_redirected_pairing_storage_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("airplay");
        let load = || ReceiverPairing::load(&dir, "192.168.1.1:7000".parse().unwrap());
        let record = load().unwrap();
        let other = home.path().join("elsewhere");
        fs::write(&other, "unchanged").unwrap();
        symlink(&other, &record.file).unwrap();
        assert!(load().is_err());
        assert_eq!(fs::read_to_string(other).unwrap(), "unchanged");
        fs::remove_file(&record.file).unwrap();
        record.save().unwrap();
        fs::set_permissions(&record.file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load().is_err());
        fs::remove_file(&record.file).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(load().is_err());
    }

    #[test]
    fn only_an_explicit_pairing_refusal_triggers_a_fresh_challenge() {
        let error = |code| Event::Error((&tvpipe::Error::auth("test").with_code(code)).into());
        assert!(pairing_required(&error("pairing-required")));
        assert!(!pairing_required(&error("connection-refused")));
        assert!(!pairing_required(&Event::Keyframe));
    }

    #[test]
    fn only_configured_private_receivers_appear_and_the_page_sees_only_names() {
        assert!(AirPlay::new("", None, |_| {}).menu().is_none());
        let output = AirPlay::new(
            "Room=192.168.1.9,Hall=10.1.1.2:53001,bad=example.com,=10.1.2.3,public=8.8.8.8,\
             local=127.0.0.1,meta=169.254.169.254,invalid=10.1.2.3:0",
            None,
            |_| {},
        );
        assert_eq!(
            output.menu(),
            Some(json!({"state":"idle","targets":["Room","Hall"],"audio":false}))
        );
        assert_eq!(output.targets[0].address.port(), 7000);
        assert_eq!(output.targets[1].address.port(), 53001);
    }

    #[test]
    fn a_scaled_display_uses_physical_pixels_and_keeps_the_whole_annex_b_payload() {
        let mut bytes = Vec::new();
        push_video_header(
            &mut bytes,
            Codec::H264,
            FRAME_KEY,
            2,
            0,
            3200,
            2128,
            Reference::None,
        );
        assert!(picture(&bytes).is_err());
        let payload = [0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x65];
        bytes.extend_from_slice(&payload);
        let frame = picture(&bytes).unwrap();
        assert_eq!(frame.size, (3200, 2128));
        assert!(frame.key);
        assert_eq!(frame.data, payload);
        bytes[1] &= 0xf0;
        assert!(!picture(&bytes).unwrap().key);
        for i in [0, 1, 4, 5] {
            let mut bad = bytes.clone();
            bad[i] = 0xff;
            assert!(picture(&bad).is_err());
        }
        bytes[6..8].fill(0);
        assert!(picture(&bytes).is_err());
    }

    #[tokio::test]
    async fn probing_accepts_only_single_stripe_eight_bit_subsampled_video() {
        for (stripes, depth, fullcolor, valid) in [
            (1, 8, false, true),
            (2, 8, false, false),
            (1, 10, false, false),
            (1, 8, true, false),
        ] {
            let capture = Arc::new(FakeCapture::default());
            *capture.capturing.lock() = true;
            *capture.info.lock() = Some(pixelflux::StreamInfo {
                info: pixelflux::report::StreamInfo {
                    stripes,
                    bit_depth: depth,
                    fullcolor,
                    codec: "h264",
                    ..Default::default()
                },
                renderer: None,
            });
            let read = probe(capture.clone());
            tokio::pin!(read);
            tokio::select! {
                biased;
                _ = &mut read => panic!("a probe must wait for a frame"),
                () = tokio::task::yield_now() => {}
            }
            assert!(capture.has("idr"));
            capture.deliver(1, 1, true);
            assert_eq!(
                read.await,
                if valid {
                    Ok((1920, 1080))
                } else {
                    Err("format")
                }
            );
        }
    }

    #[tokio::test]
    async fn a_challenge_takes_one_numeric_code_from_the_originating_controller() {
        let output = AirPlay::new("Room=192.168.1.2", None, |_| {});
        let cancel = CancellationToken::new();
        let (tx, mut rx) = oneshot::channel();
        *output.session.lock() = Some(Session {
            owner: "one".into(),
            target: 0,
            live: false,
            audio: false,
            cancel: cancel.clone(),
            answer: Some(tx),
        });
        let capture = Arc::new(FakeCapture::default());
        let source = || -> Source {
            let handle = capture.clone();
            Box::new(move |_| Some(handle.clone()))
        };
        let reply: Reply = Arc::new(|data| assert_eq!(data, json!({"state":"connecting"})));
        output.command("two", "stop", source(), reply.clone());
        assert!(!cancel.is_cancelled());
        output.command("two", "pin,4321", source(), reply.clone());
        output.command("one", "pin,4321", Box::new(|_| None), reply.clone());
        for malformed in ["pin,123", "pin,123456789", "pin,abcd", "pin,1234,5"] {
            output.command("one", malformed, source(), reply.clone());
        }
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        output.command("one", "pin,0031", source(), reply.clone());
        assert_eq!(rx.await.unwrap(), "0031");
        assert!(output.session.lock().as_ref().unwrap().answer.is_none());
        output.command("one", "stop", Box::new(|_| None), reply);
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn losing_the_display_cancels_the_probe_without_contacting_a_receiver() {
        let output = AirPlay::new("Room=192.168.1.2", None, |_| {});
        let capture = Arc::new(FakeCapture::default());
        *capture.capturing.lock() = true;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reply: Reply = Arc::new(move |data| tx.send(data).unwrap());
        output.command(
            "one",
            "start,192.168.1.2",
            Box::new(|_| None),
            reply.clone(),
        );
        assert!(rx.try_recv().is_err());
        output.command("one", "start,0", Box::new(|_| None), reply.clone());
        assert_eq!(rx.recv().await.unwrap()["state"], "unavailable");
        let owner = Mutex::new(Some(capture));
        output.command(
            "one",
            "start,0",
            Box::new(move |_| owner.lock().take().map(|c| -> Arc<dyn CaptureHandle> { c })),
            reply,
        );
        assert_eq!(rx.recv().await.unwrap()["state"], "connecting");
        let status = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status["state"], "unavailable");
        assert!(output.session.lock().is_none());
    }
}
