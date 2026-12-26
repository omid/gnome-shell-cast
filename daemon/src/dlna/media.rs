//! Picks a format that a renderer plays, and builds the pipeline for it.

use std::os::fd::RawFd;

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use log::info;

use crate::pipeline::{self, StreamSettings};
use crate::streaming::encoder;

/// What the DLNA flags promise: a live stream without seeking, by the rules of
/// DLNA 1.5, that the renderer may stall for a moment.
const FEATURES: &str =
    "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// MIME types for an MPEG transport stream, best first. `video/mpeg` is what
/// DLNA itself uses for it, but TVs also list it for old MPEG program streams.
const TRANSPORT_STREAM: &[&str] = &[
    "video/mp2t",
    "video/x-mpegts",
    "video/mpeg",
    "video/vnd.dlna.mpeg-tts",
];
const MP3: &[&str] = &["audio/mpeg", "audio/mp3", "audio/x-mp3", "audio/mpeg3"];
const AAC: &[&str] = &["audio/vnd.dlna.adts", "audio/aac", "audio/x-aac"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// H.264 with AAC in an MPEG transport stream.
    H264,
    Mp3,
    Aac,
    /// Uncompressed 16-bit audio, which every DLNA audio renderer plays.
    Pcm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    pub codec: Codec,
    pub mime: String,
}

impl Format {
    fn new(codec: Codec, mime: &str) -> Self {
        Self {
            codec,
            mime: mime.to_owned(),
        }
    }

    pub const fn name(&self) -> &'static str {
        match self.codec {
            Codec::H264 => "h264",
            Codec::Mp3 => "mp3",
            Codec::Aac => "aac",
            Codec::Pcm => "pcm",
        }
    }

    pub const fn file_name(&self) -> &'static str {
        match self.codec {
            Codec::H264 => "screen.ts",
            Codec::Mp3 => "audio.mp3",
            Codec::Aac => "audio.aac",
            Codec::Pcm => "audio.l16",
        }
    }

    /// The `contentFeatures.dlna.org` header, also part of the protocol info.
    pub const fn features() -> &'static str {
        FEATURES
    }

    pub fn protocol_info(&self) -> String {
        format!("http-get:*:{}:{FEATURES}", self.mime)
    }
}

/// The MIME type of a protocol info, if it is one for HTTP.
fn mime_of(protocol: &str) -> Option<&str> {
    let mut fields = protocol.splitn(4, ':');
    let is_http = matches!(fields.next()?, "http-get" | "*");
    let mime = fields.nth(1)?;
    is_http.then_some(mime)
}

/// The first of `wanted` that `sink` lists, in the spelling of the device.
fn listed(sink: &[String], wanted: &[&str]) -> Option<String> {
    wanted.iter().find_map(|wanted| {
        sink.iter()
            .filter_map(|protocol| mime_of(protocol))
            .find(|mime| {
                let plain = mime.split(';').next().unwrap_or(mime);
                plain.trim().eq_ignore_ascii_case(wanted)
            })
            .map(str::to_owned)
    })
}

fn plays_anything(sink: &[String]) -> bool {
    sink.iter().any(|protocol| mime_of(protocol) == Some("*"))
}

pub fn plays_video(sink: &[String]) -> bool {
    plays_anything(sink) || listed(sink, TRANSPORT_STREAM).is_some()
}

pub fn video_format(sink: &[String]) -> Format {
    let mime = listed(sink, TRANSPORT_STREAM);
    Format::new(Codec::H264, mime.as_deref().unwrap_or("video/mpeg"))
}

/// Compressed audio first, because it survives a weak Wi-Fi. A renderer that
/// does not say what it plays gets MP3.
pub fn audio_format(sink: &[String]) -> Format {
    let has_mp3 = gst::ElementFactory::find("lamemp3enc").is_some();
    let has_aac = pipeline::find_aac_encoder().is_some();
    if has_mp3 && let Some(mime) = listed(sink, MP3) {
        return Format::new(Codec::Mp3, &mime);
    }
    if has_aac && let Some(mime) = listed(sink, AAC) {
        return Format::new(Codec::Aac, &mime);
    }
    if listed(sink, &["audio/l16"]).is_none() && has_mp3 {
        return Format::new(Codec::Mp3, "audio/mpeg");
    }
    Format::new(Codec::Pcm, "audio/L16;rate=44100;channels=2")
}

/// The pipeline from the captured screen and the system audio to an appsink
/// named `sink`.
pub fn build(
    format: &Format,
    video: Option<(RawFd, u32)>,
    settings: &StreamSettings,
    monitor: Option<&str>,
) -> Result<gst::Pipeline> {
    let description = match video {
        Some(video) => screen_description(video, settings, monitor)?,
        None => audio_description(
            format.codec,
            settings,
            monitor.ok_or_else(|| anyhow!("no system audio monitor found"))?,
        )?,
    };
    info!("DLNA pipeline: {description}");
    gst::parse::launch(&description)
        .context("building the GStreamer pipeline (are gst-plugins-good/bad/ugly installed?)")?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("parsed element is not a pipeline"))
}

pub(super) fn screen_description(
    (fd, node): (RawFd, u32),
    settings: &StreamSettings,
    monitor: Option<&str>,
) -> Result<String> {
    let resolved = settings.resolve_local();
    // TVs expect a TV format, whatever the shape of the window: the picture is
    // scaled to Full HD, with borders, unless another size was chosen.
    let (width, height) = settings.size.unwrap_or((1920, 1080));
    let fps = resolved.fps.max(1);
    // One key frame per second: a TV can only start at one.
    let video_encoder =
        pipeline::find_h264_encoder(resolved.video_bitrate_kbps, fps, settings.encoding)
            .ok_or_else(|| anyhow!(encoder::policy_failure_message(settings.encoding)))?;
    let audio = monitor
        .zip(pipeline::find_aac_encoder())
        .map(|(monitor, aac)| {
            let bitrate = audio_bitrate(settings, 192);
            format!(
                " pulsesrc device={monitor} provide-clock=false ! queue ! audioconvert \
                 ! audioresample ! audio/x-raw,rate=48000,channels=2 \
                 ! {aac} bitrate={bitrate}000 ! aacparse ! queue ! mux."
            )
        })
        .unwrap_or_default();
    Ok(format!(
        "pipewiresrc fd={fd} path={node} do-timestamp=true keepalive-time=1000 resend-last=true \
         ! queue leaky=downstream max-size-buffers=3 max-size-bytes=0 max-size-time=0 \
         ! videoconvert ! videoscale add-borders=true ! videorate \
         ! video/x-raw,format={},framerate={fps}/1,width={width},height={height},pixel-aspect-ratio=1/1 \
         ! {video_encoder} ! h264parse config-interval=-1 ! queue \
         ! mpegtsmux name=mux alignment=7 ! {SINK}{audio}",
        settings.encoding.format.caps_format()
    ))
}

const SINK: &str = "appsink name=sink sync=false max-buffers=256 drop=false";

pub(super) fn audio_description(
    codec: Codec,
    settings: &StreamSettings,
    monitor: &str,
) -> Result<String> {
    let encode = match codec {
        Codec::Mp3 => format!(
            "lamemp3enc target=bitrate cbr=true bitrate={}",
            mp3_bitrate(audio_bitrate(settings, 256))
        ),
        Codec::Aac => format!(
            "{} bitrate={}000 ! aacparse ! audio/mpeg,mpegversion=4,stream-format=adts",
            pipeline::find_aac_encoder().context("no AAC encoder found")?,
            audio_bitrate(settings, 192)
        ),
        Codec::Pcm => "audio/x-raw,format=S16BE".to_owned(),
        Codec::H264 => return Err(anyhow!("a screen cast needs a captured screen")),
    };
    Ok(format!(
        "pulsesrc device={monitor} provide-clock=false ! queue ! audioconvert ! audioresample \
         ! audio/x-raw,rate=44100,channels=2 ! {encode} ! {SINK}"
    ))
}

fn audio_bitrate(settings: &StreamSettings, automatic: i32) -> i32 {
    settings
        .audio_bitrate_kbps
        .unwrap_or(automatic)
        .clamp(64, 320)
}

/// MP3 only has certain bitrates; the encoder refuses all others.
fn mp3_bitrate(wanted: i32) -> i32 {
    [320, 256, 224, 192, 160, 128, 112, 96, 80]
        .into_iter()
        .find(|rate| *rate <= wanted)
        .unwrap_or(64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| (*e).to_owned()).collect()
    }

    #[test]
    fn a_speaker_is_not_offered_the_screen() {
        assert!(!plays_video(&sink(&["http-get:*:audio/mpeg:*"])));
        assert!(!plays_video(&[]));
        assert!(!plays_video(&sink(&["rtsp-rtp-udp:*:video/mpeg:*"])));
        assert!(plays_video(&sink(&["http-get:*:video/MP2T:*"])));
        assert!(plays_video(&sink(&["http-get:*:*:*"])));
    }

    #[test]
    fn the_transport_stream_is_named_as_the_device_does() {
        let tv = sink(&[
            "http-get:*:video/mpeg:DLNA.ORG_PN=MPEG_PS_PAL",
            "http-get:*:video/MP2T:*",
        ]);
        assert_eq!(video_format(&tv).mime, "video/MP2T");
        assert_eq!(video_format(&sink(&["*:*:*:*"])).mime, "video/mpeg");
    }

    #[test]
    fn audio_falls_back_to_what_every_renderer_plays() {
        gst::init().unwrap();
        let pcm_only = sink(&["http-get:*:audio/L16;rate=44100;channels=2:DLNA.ORG_PN=LPCM"]);
        assert_eq!(audio_format(&pcm_only).codec, Codec::Pcm);
    }

    #[test]
    fn mp3_bitrates_are_ones_that_exist() {
        assert_eq!(mp3_bitrate(320), 320);
        assert_eq!(mp3_bitrate(300), 256);
        assert_eq!(mp3_bitrate(64), 64);
    }
}
