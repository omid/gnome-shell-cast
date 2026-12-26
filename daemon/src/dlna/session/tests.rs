use std::io::{Read, Write};
use std::net::TcpListener;

use parking_lot::Mutex;

use super::*;
use crate::dlna::renderer::Sonos;
use crate::dlna::soap::Service;

/// A renderer that logs the actions it gets and answers like a script says.
struct Fake {
    renderer: Renderer,
    log: Arc<Mutex<Vec<String>>>,
}

type Answer = Box<dyn Fn(&str, usize) -> (u16, String) + Send>;

/// `answer` gets the action and how often it was called before.
fn fake(answer: Answer) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&log);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = Vec::new();
            let mut byte = [0; 4096];
            let text = loop {
                let length = stream.read(&mut byte).unwrap();
                request.extend_from_slice(&byte[..length]);
                let text = String::from_utf8_lossy(&request).into_owned();
                if length == 0 || text.contains("</s:Envelope>") {
                    break text;
                }
            };
            let action = text
                .split_once('#')
                .and_then(|(_, rest)| rest.split_once('"'))
                .map_or(String::new(), |(action, _)| action.to_owned());
            let before = seen.lock().iter().filter(|a| **a == action).count();
            seen.lock().push(action.clone());
            let (status, arguments) = answer(&action, before);
            let body = format!(
                "<s:Envelope xmlns:s=\"x\"><s:Body><u:{action}Response xmlns:u=\"y\">{arguments}\
                 </u:{action}Response></s:Body></s:Envelope>"
            );
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    Fake {
        renderer: Renderer {
            udn: "uuid:1".into(),
            name: "TV".into(),
            address,
            transport: Service {
                control_url: format!("http://{address}/av"),
                service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
            },
            volume: None,
            sink: Vec::new(),
            sonos: None,
        },
        log,
    }
}

fn error(code: u32) -> (u16, String) {
    (500, format!("<errorCode>{code}</errorCode>"))
}

fn ok(arguments: &str) -> (u16, String) {
    (200, arguments.to_owned())
}

#[test]
fn a_busy_tv_is_asked_again() {
    let tv = fake(Box::new(|action, before| match (action, before) {
        ("Stop", _) | ("Play", 0) => error(701),
        _ => ok(""),
    }));
    let (_quit, quit_rx) = channel();
    play(
        &tv.renderer,
        "http://1.2.3.4/a",
        &media::video_format(&[]),
        &quit_rx,
    )
    .unwrap();
    assert_eq!(
        *tv.log.lock(),
        ["Stop", "SetAVTransportURI", "Play", "Play"]
    );
}

#[test]
fn a_refused_format_is_an_error_at_once() {
    let tv = fake(Box::new(|action, _| match action {
        "SetAVTransportURI" => error(714),
        _ => ok(""),
    }));
    let (_quit, quit_rx) = channel();
    let format = media::video_format(&[]);
    let refused = play(&tv.renderer, "http://1.2.3.4/a", &format, &quit_rx).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "The device refused the request (UPnP error 714)."
    );
    assert_eq!(*tv.log.lock(), ["Stop", "SetAVTransportURI"]);
}

#[test]
fn another_app_taking_over_ends_the_cast() {
    let tv = fake(Box::new(|action, before| match (action, before) {
        ("GetTransportInfo", _) => ok("<CurrentTransportState>PLAYING</CurrentTransportState>"),
        ("GetMediaInfo", 0) => ok("<CurrentURI>http://1.2.3.4/token/a</CurrentURI>"),
        _ => ok("<CurrentURI>spotify:1</CurrentURI>"),
    }));
    let (_quit, quit_rx) = channel();
    assert_eq!(
        follow(&tv.renderer, "token", &quit_rx).as_deref(),
        Some("playing something else")
    );
}

#[test]
fn stopping_here_is_not_reported_as_an_end() {
    let tv = fake(Box::new(|_, _| ok("")));
    let (quit, quit_rx) = channel::<()>();
    drop(quit);
    assert_eq!(follow(&tv.renderer, "token", &quit_rx), None);
}

#[test]
fn only_a_sonos_gets_a_radio_station() {
    let mut speaker = fake(Box::new(|_, _| ok(""))).renderer;
    let mp3 = Format {
        codec: Codec::Mp3,
        mime: "audio/mpeg".into(),
    };
    assert_eq!(stream_uri(&speaker, "http://a/b", &mp3), "http://a/b");
    speaker.sonos = Some(Sonos::for_test());
    assert_eq!(
        stream_uri(&speaker, "http://a/b", &mp3),
        "x-rincon-mp3radio://a/b"
    );
    assert!(metadata(&speaker, "http://a/b?c&d", &mp3).contains("SA_RINCON"));
}

#[test]
fn the_metadata_is_xml() {
    let tv = fake(Box::new(|_, _| ok(""))).renderer;
    let didl = metadata(&tv, "http://a/b?c&d", &media::video_format(&[]));
    let document = roxmltree::Document::parse(&didl).unwrap();
    let res = document
        .descendants()
        .find(|n| n.tag_name().name() == "res")
        .unwrap();
    assert_eq!(res.text(), Some("http://a/b?c&d"));
    assert!(
        res.attribute("protocolInfo")
            .unwrap()
            .starts_with("http-get:*:video/mpeg:DLNA.ORG_OP=00")
    );
}

#[test]
fn volume_steps_match_the_range_of_the_device() {
    assert_eq!(to_steps(0.5, 100), 50);
    assert_eq!(to_steps(2.0, 63), 63);
    assert!((to_fraction(25, 50) - 0.5).abs() < f64::EPSILON);
    assert!((to_fraction(80, 50) - 1.0).abs() < f64::EPSILON);
}

/// Plays a test picture and the system audio on the renderer that is described
/// at `$GSC_TEST_RENDERER`.
#[test]
#[ignore = "needs a real renderer"]
fn a_real_renderer_plays_the_stream() {
    gst::init().unwrap();
    let location = std::env::var("GSC_TEST_RENDERER").unwrap();
    let renderer = Arc::new(Renderer::load(&location).unwrap().unwrap());
    let monitor = std::env::var("GSC_TEST_MONITOR").unwrap();
    for is_video in [false, true] {
        let format = if is_video {
            media::video_format(&renderer.sink)
        } else {
            media::audio_format(&renderer.sink)
        };
        let settings = StreamSettings::default();
        let description = if is_video {
            media::screen_description((0, 0), &settings, Some(&monitor))
                .unwrap()
                .replace("pipewiresrc fd=0 path=0 do-timestamp=true keepalive-time=1000 resend-last=true", "videotestsrc is-live=true")
        } else {
            media::audio_description(format.codec, &settings, &monitor).unwrap()
        };
        let pipeline = gst::parse::launch(&description)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let broadcast = Broadcast::default();
        attach(&pipeline, &broadcast).unwrap();
        let _stop = PipelineStop(pipeline.clone());
        pipeline.set_state(gst::State::Playing).unwrap();
        let server = StreamServer::start(&format, broadcast.clone()).unwrap();
        let url = server.url(http::local_ip_towards(renderer.address.ip()).unwrap());

        let (quit, quit_rx) = channel();
        play(&renderer, &url, &format, &quit_rx).unwrap();
        let state = || {
            soap::call(&renderer.transport, "GetTransportInfo", &[INSTANCE]).unwrap()
                ["CurrentTransportState"]
                .clone()
        };
        thread::sleep(Duration::from_secs(8));
        assert!(broadcast.was_fetched());
        assert_eq!(state(), "PLAYING", "{format:?}");
        assert!(is_ours(&renderer, &server.token));
        let position = soap::call(&renderer.transport, "GetPositionInfo", &[INSTANCE]).unwrap();
        println!("{format:?}: {position:?}");
        drop(quit);
        stop(&renderer);
        thread::sleep(Duration::from_secs(1));
        assert_ne!(state(), "PLAYING");
    }
}
