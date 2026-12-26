//! One cast to a DLNA renderer, from the first request to the last.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use log::{debug, info, warn};
use tokio::sync::{mpsc, oneshot};

use super::media::{self, Codec, Format};
use super::renderer::{Renderer, Volume};
use super::serve::{Broadcast, StreamServer};
use super::soap::{self, UpnpError, escape};
use crate::capture::Capture;
use crate::discovery::Device;
use crate::pipeline::{self, PipelineStop, StreamSettings};
use crate::{CastDetails, SharedState, http};

const INSTANCE: (&str, &str) = ("InstanceID", "0");
/// TVs need a moment between a new address and playing it, and say "transition
/// not available" until then.
const PLAY_ATTEMPTS: u32 = 10;
const NOT_NOW: &[u32] = &[701, 705, 715, 716];
/// A renderer that has not asked for the stream by then never will.
const FETCH_TIME: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_secs(2);
/// Unanswered or "stopped" polls in a row that end the cast.
const PATIENCE: u32 = 3;

pub async fn run(
    state: &Arc<SharedState>,
    device: &Device,
    renderer: &Arc<Renderer>,
    capture: Option<&Capture>,
    settings: &StreamSettings,
    stop_rx: &mut oneshot::Receiver<()>,
) -> Result<()> {
    let format = if capture.is_some() {
        media::video_format(&renderer.sink)
    } else {
        media::audio_format(&renderer.sink)
    };
    let monitor = pipeline::default_audio_monitor().await;
    if monitor.is_none() {
        warn!("no audio monitor found, casting video only");
    }

    let pipeline = media::build(
        &format,
        capture.map(|c| (c.fd.as_raw_fd(), c.node_id)),
        settings,
        monitor.as_deref(),
    )?;
    let broadcast = Broadcast::default();
    attach(&pipeline, &broadcast)?;
    let _pipeline_stop = PipelineStop(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .context("starting the GStreamer pipeline")?;

    let server = StreamServer::start(&format, broadcast.clone())?;
    let url = server.url(http::local_ip_towards(device.addr)?);
    start_volume(state, renderer);

    let mut player = Player::start(Arc::clone(renderer), url, format.clone(), &server.token);
    let watch = watch(
        state,
        device,
        &pipeline,
        &broadcast,
        &format,
        capture,
        &mut player,
    );
    let result = tokio::select! {
        _ = stop_rx => {
            info!("stop requested");
            Ok(())
        }
        result = watch => result,
    };
    // Before the stream ends, or the renderer reports an error on its screen.
    player.stop().await;
    result
}

/// Follows the cast until something ends it.
async fn watch(
    state: &SharedState,
    device: &Device,
    pipeline: &gst::Pipeline,
    broadcast: &Broadcast,
    format: &Format,
    capture: Option<&Capture>,
    player: &mut Player,
) -> Result<()> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow!("pipeline has no bus"))?;
    let started = Instant::now();
    let mut is_casting = false;
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let closed = async {
        match capture {
            Some(capture) => capture.closed().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(closed);
    loop {
        tokio::select! {
            () = &mut closed => {
                info!("screen sharing was stopped from the system menu");
                return Ok(());
            }
            end = player.end.recv() => return match end {
                Some(End::Failed(e)) => Err(e),
                Some(End::Stopped(reason)) => {
                    info!("the renderer ended the cast: {reason}");
                    state.set_last_event("ended", &reason);
                    Ok(())
                }
                None => Err(anyhow!("the connection to the device ended")),
            },
            _ = tick.tick() => {}
        }

        while let Some(message) = bus.pop() {
            if let gst::MessageView::Error(e) = message.view() {
                return Err(anyhow!("pipeline error: {}", e.error()));
            }
        }
        if !is_casting && broadcast.was_fetched() {
            is_casting = true;
            state.set_details(CastDetails {
                transport: "dlna".to_owned(),
                codec: format.name().to_owned(),
                encoder: pipeline::encoder_element(pipeline).unwrap_or_default(),
                ..CastDetails::default()
            });
            state.set_status("casting", &device.id);
        }
        if !is_casting && started.elapsed() > FETCH_TIME {
            return Err(anyhow!(
                "The device did not fetch the stream. A firewall on this computer may block TCP ports 47300-47309."
            ));
        }
        if is_casting
            && state.details().format.is_empty()
            && let Some(format) = pipeline::negotiated_format(pipeline)
        {
            state.set_detail_format(&format);
        }
    }
}

/// Feeds the encoded stream from the pipeline to the server.
fn attach(pipeline: &gst::Pipeline, broadcast: &Broadcast) -> Result<()> {
    let sink = pipeline
        .by_name("sink")
        .and_then(|e| e.downcast::<AppSink>().ok())
        .ok_or_else(|| anyhow!("the pipeline has no appsink"))?;
    let broadcast = broadcast.clone();
    sink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer() {
                    let is_key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let data = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    broadcast.push(&Arc::from(data.as_slice()), is_key);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(())
}

enum End {
    /// Playback never started.
    Failed(anyhow::Error),
    /// The renderer stopped, or plays something else now.
    Stopped(String),
}

/// Controls playback from a thread, because the requests block.
struct Player {
    quit: Option<std::sync::mpsc::Sender<()>>,
    end: mpsc::UnboundedReceiver<End>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Player {
    fn start(renderer: Arc<Renderer>, url: String, format: Format, token: &str) -> Self {
        let (quit, quit_rx) = channel();
        let (end_tx, end) = mpsc::unbounded_channel();
        let token = token.to_owned();
        let thread = thread::Builder::new()
            .name("dlna-control".into())
            .spawn(move || {
                let target = renderer.player();
                let result = play(&target, &url, &format, &quit_rx);
                let started = result.is_ok();
                match result {
                    Ok(()) => {
                        if let Some(reason) = follow(&target, &token, &quit_rx) {
                            let _ = end_tx.send(End::Stopped(reason));
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = end_tx.send(End::Failed(e));
                    }
                }
                if started || is_ours(&target, &token) {
                    stop(&target);
                }
            })
            .inspect_err(|e| warn!("could not start the DLNA control thread: {e}"))
            .ok();
        Self {
            quit: Some(quit),
            end,
            thread,
        }
    }

    /// Ends playback and waits until the renderer knows.
    async fn stop(mut self) {
        self.quit.take();
        if let Some(thread) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

/// Waits; `false` when the cast was stopped meanwhile.
fn wait(quit: &Receiver<()>, time: Duration) -> bool {
    matches!(quit.recv_timeout(time), Err(RecvTimeoutError::Timeout))
}

fn play(target: &Renderer, url: &str, format: &Format, quit: &Receiver<()>) -> Result<()> {
    let transport = &target.transport;
    // Many TVs only take a new address when stopped; others refuse to stop when
    // there is nothing to stop.
    if let Err(e) = soap::call(transport, "Stop", &[INSTANCE]) {
        debug!("{}: Stop: {e:#}", target.name);
    }
    let uri = stream_uri(target, url, format);
    let metadata = metadata(target, url, format);
    info!("{} plays {uri} ({})", target.name, format.mime);
    retry(quit, || {
        soap::call(
            transport,
            "SetAVTransportURI",
            &[
                INSTANCE,
                ("CurrentURI", &uri),
                ("CurrentURIMetaData", &metadata),
            ],
        )
        .map(drop)
    })?;
    retry(quit, || {
        soap::call(transport, "Play", &[INSTANCE, ("Speed", "1")]).map(drop)
    })
}

/// Repeats a request while the renderer says that it is not ready for it.
fn retry(quit: &Receiver<()>, request: impl Fn() -> Result<()>) -> Result<()> {
    let mut attempt: u32 = 1;
    loop {
        let error = match request() {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        let not_now = error
            .downcast_ref::<UpnpError>()
            .is_some_and(|e| NOT_NOW.contains(&e.code));
        if !not_now || attempt >= PLAY_ATTEMPTS || !wait(quit, Duration::from_millis(500)) {
            return Err(error);
        }
        attempt = attempt.saturating_add(1);
    }
}

fn stop(target: &Renderer) {
    match soap::call(&target.transport, "Stop", &[INSTANCE]) {
        Ok(_) => info!("stopped {}", target.name),
        Err(e) => warn!("could not stop {}: {e:#}", target.name),
    }
}

/// Watches the renderer until the cast is stopped here (`None`) or there.
fn follow(target: &Renderer, token: &str, quit: &Receiver<()>) -> Option<String> {
    let mut has_played = false;
    let mut stopped: u32 = 0;
    let mut silent: u32 = 0;
    while wait(quit, POLL) {
        let transport_state = match soap::call(&target.transport, "GetTransportInfo", &[INSTANCE]) {
            Ok(mut reply) => reply.remove("CurrentTransportState").unwrap_or_default(),
            Err(e) => {
                debug!("{}: no transport state: {e:#}", target.name);
                silent = silent.saturating_add(1);
                if silent >= PATIENCE {
                    return Some("no answer".to_owned());
                }
                continue;
            }
        };
        silent = 0;
        has_played |= transport_state == "PLAYING";
        if matches!(transport_state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT") {
            stopped = stopped.saturating_add(1);
            if has_played && stopped >= PATIENCE {
                return Some("stopped".to_owned());
            }
        } else {
            stopped = 0;
        }
        if !is_ours(target, token) {
            return Some("playing something else".to_owned());
        }
    }
    None
}

/// Whether the renderer still has our stream. One that does not tell has it.
fn is_ours(target: &Renderer, token: &str) -> bool {
    soap::call(&target.transport, "GetMediaInfo", &[INSTANCE])
        .ok()
        .and_then(|mut reply| reply.remove("CurrentURI"))
        .is_none_or(|uri| uri.is_empty() || uri.contains(token))
}

/// A Sonos plays an endless MP3 only when told that it is a radio station.
fn stream_uri(target: &Renderer, url: &str, format: &Format) -> String {
    if target.sonos.is_some() && format.codec == Codec::Mp3 {
        url.replacen("http://", "x-rincon-mp3radio://", 1)
    } else {
        url.to_owned()
    }
}

/// The DIDL-Lite description of the stream; many TVs play nothing without it.
fn metadata(target: &Renderer, url: &str, format: &Format) -> String {
    let title = crate::session::hostname().unwrap_or_else(|| "GNOME".to_owned());
    let class = if format.codec == Codec::H264 {
        "object.item.videoItem"
    } else {
        "object.item.audioItem.audioBroadcast"
    };
    let sonos = if target.sonos.is_some() {
        "<desc id=\"cdudn\" nameSpace=\"urn:schemas-rinconnetworks-com:metadata-1-0/\">\
         SA_RINCON65031_</desc>"
    } else {
        ""
    };
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\"><dc:title>{}</dc:title>\
         <upnp:class>{class}</upnp:class>\
         <res protocolInfo=\"{}\">{}</res>{sonos}</item></DIDL-Lite>",
        escape(&title),
        escape(&format.protocol_info()),
        escape(url)
    )
}

/// Connects the extension's slider to the renderer's volume. The thread ends
/// when the session clears the channel.
fn start_volume(state: &Arc<SharedState>, renderer: &Renderer) {
    let Some(volume) = renderer.volume.clone() else {
        return;
    };
    let (levels, requested) = channel();
    state.set_volume_channel(Some(levels));
    let state = Arc::clone(state);
    let spawned = thread::Builder::new()
        .name("dlna-volume".into())
        .spawn(move || follow_volume(&state, &volume, &requested));
    if let Err(e) = spawned {
        warn!("could not start the DLNA volume thread: {e}");
    }
}

fn follow_volume(state: &SharedState, volume: &Volume, requested: &Receiver<f64>) {
    let mut known = None;
    loop {
        match get_volume(volume) {
            Ok(level) if known != Some(level) => {
                known = Some(level);
                state.set_cast_volume(to_fraction(level, volume.max));
            }
            Ok(_) => {}
            Err(e) => debug!("no volume: {e:#}"),
        }
        let level = match requested.recv_timeout(POLL) {
            // Only the last position of a drag matters.
            Ok(level) => requested.try_iter().last().unwrap_or(level),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let level = to_steps(level, volume.max);
        match set_volume(volume, level) {
            Ok(()) => {
                known = Some(level);
                state.set_cast_volume(to_fraction(level, volume.max));
            }
            Err(e) => warn!("could not set the volume: {e:#}"),
        }
    }
}

const CHANNEL: (&str, &str) = ("Channel", "Master");

fn get_volume(volume: &Volume) -> Result<u16> {
    soap::call(&volume.service, "GetVolume", &[INSTANCE, CHANNEL])?
        .get("CurrentVolume")
        .and_then(|level| level.trim().parse().ok())
        .ok_or_else(|| anyhow!("the reply has no volume"))
}

fn set_volume(volume: &Volume, level: u16) -> Result<()> {
    let level = level.to_string();
    soap::call(
        &volume.service,
        "SetVolume",
        &[INSTANCE, CHANNEL, ("DesiredVolume", &level)],
    )
    .map(drop)
}

#[allow(clippy::float_arithmetic, reason = "a volume is a fraction over D-Bus")]
fn to_fraction(level: u16, max: u16) -> f64 {
    (f64::from(level) / f64::from(max.max(1))).clamp(0.0, 1.0)
}

#[allow(
    clippy::float_arithmetic,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to the range of the device"
)]
fn to_steps(fraction: f64, max: u16) -> u16 {
    (fraction.clamp(0.0, 1.0) * f64::from(max)).round() as u16
}

#[cfg(test)]
mod tests;
