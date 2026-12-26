//! Finds media renderers with SSDP, the search protocol of `UPnP`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use super::media;
use super::renderer::{Renderer, host_of};
use crate::discovery::{CA_VIDEO_OUT, Device, Kind};
use crate::{Event, SharedState};

const SSDP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);
const TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
/// How long devices get to answer; the search asks them for a second at most.
const ANSWER_TIME: Duration = Duration::from_millis(1800);
/// The first searches follow each other quickly, because UDP loses packets and
/// the menu is usually open already.
const FIRST_PAUSE: Duration = Duration::from_secs(4);
const PAUSE: Duration = Duration::from_secs(30);
const QUICK_ROUNDS: u32 = 3;
/// Searches in a row that a device may miss before it is dropped.
const MISSES: u32 = 3;
/// More descriptions than any home has; bounds what a search can start.
const MAX_LOCATIONS: usize = 64;

/// Searches for the daemon's whole lifetime, like the mDNS discovery: best
/// effort, on its own thread.
pub fn start(state: Arc<SharedState>) {
    if let Err(e) = thread::Builder::new()
        .name("ssdp-discovery".into())
        .spawn(move || run(&state))
    {
        warn!("could not start the DLNA discovery thread: {e}");
    }
}

#[allow(
    clippy::infinite_loop,
    reason = "the thread searches until the daemon exits"
)]
fn run(state: &SharedState) {
    let mut missed: HashMap<String, u32> = HashMap::new();
    let mut round: u32 = 0;
    loop {
        let found = search();
        update(state, found, &mut missed);
        round = round.saturating_add(1);
        thread::sleep(if round < QUICK_ROUNDS {
            FIRST_PAUSE
        } else {
            PAUSE
        });
    }
}

/// Brings `state.devices` in step with the renderers of one search.
fn update(state: &SharedState, found: Vec<Renderer>, missed: &mut HashMap<String, u32>) {
    let mut changed = false;
    let mut devices = state.devices.lock();
    for renderer in found {
        let device = device(renderer);
        missed.insert(device.id.clone(), 0);
        if devices.get(&device.id) != Some(&device) {
            info!("found {} at {} (DLNA)", device.name, device.addr);
            devices.insert(device.id.clone(), device);
            changed = true;
        }
    }
    missed.retain(|id, count| {
        *count = count.saturating_add(1);
        // A device that was just found is at 1 now.
        let keep = *count <= MISSES;
        if !keep {
            info!("lost {id}");
            changed |= devices.remove(id).is_some();
        }
        keep
    });
    drop(devices);
    if changed {
        let _ = state.events.send(Event::Devices);
    }
}

fn device(renderer: Renderer) -> Device {
    Device {
        // The prefix tells the extension what kind of device this is.
        id: format!("dlna:{}", renderer.udn),
        name: renderer.name.clone(),
        addr: renderer.address.ip(),
        port: renderer.address.port(),
        ca: if media::plays_video(&renderer.sink) {
            CA_VIDEO_OUT
        } else {
            0
        },
        kind: Kind::Dlna(Arc::new(renderer)),
    }
}

fn search() -> Vec<Renderer> {
    let interfaces = if_addrs::get_if_addrs().unwrap_or_else(|e| {
        warn!("could not list the network interfaces: {e}");
        Vec::new()
    });
    let own: HashSet<IpAddr> = interfaces.iter().map(if_addrs::Interface::ip).collect();
    // This computer's own renderer would play what it records. Only shown to
    // test casting without another device.
    let show_own = std::env::var_os("GSC_SHOW_OWN_RENDERERS").is_some();

    // Several interfaces and devices at once, so that a slow one delays nobody.
    let locations: HashSet<String> = thread::scope(|scope| {
        let searches: Vec<_> = own
            .iter()
            .filter_map(|ip| match ip {
                IpAddr::V4(ip) if !ip.is_loopback() => Some(*ip),
                IpAddr::V4(_) | IpAddr::V6(_) => None,
            })
            .map(|ip| scope.spawn(move || ask(ip)))
            .collect();
        searches
            .into_iter()
            .filter_map(|search| search.join().ok())
            .filter_map(|answers| {
                answers
                    .inspect_err(|e| debug!("SSDP search failed: {e}"))
                    .ok()
            })
            .flatten()
            .collect()
    });
    thread::scope(|scope| {
        let descriptions: Vec<_> = locations
            .into_iter()
            .filter(|location| {
                show_own || host_of(location).is_ok_and(|host| !own.contains(&host.ip()))
            })
            .take(MAX_LOCATIONS)
            .map(|location| {
                scope.spawn(move || {
                    Renderer::load(&location)
                        .inspect_err(|e| debug!("skipped {location}: {e:#}"))
                        .ok()
                        .flatten()
                })
            })
            .collect();
        descriptions
            .into_iter()
            .filter_map(|description| description.join().ok().flatten())
            .collect()
    })
}

/// Sends the search out of one interface and collects the description URLs.
fn ask(interface: Ipv4Addr) -> io::Result<Vec<String>> {
    let socket = UdpSocket::bind((interface, 0))?;
    socket.set_multicast_ttl_v4(2)?;
    let request = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {TARGET}\r\n\r\n"
    );
    socket.send_to(request.as_bytes(), SSDP)?;
    socket.send_to(request.as_bytes(), SSDP)?;

    let start = Instant::now();
    let mut locations = Vec::new();
    let mut buffer = [0; 2048];
    while let Some(left) = ANSWER_TIME
        .checked_sub(start.elapsed())
        .filter(|left| !left.is_zero())
    {
        socket.set_read_timeout(Some(left))?;
        let Ok((length, sender)) = socket.recv_from(&mut buffer) else {
            break;
        };
        let answer = String::from_utf8_lossy(buffer.get(..length).unwrap_or_default());
        // Only a description on the device that answered is fetched.
        if let Some(location) = location(&answer)
            && host_of(location).is_ok_and(|host| host.ip() == sender.ip())
        {
            locations.push(location.to_owned());
        }
    }
    Ok(locations)
}

/// The `LOCATION` of an answer to our search.
fn location(answer: &str) -> Option<&str> {
    let header = |name: &str| {
        answer.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    };
    (header("st")? == TARGET).then(|| header("location"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlna::soap::Service;
    use tokio::sync::mpsc;

    fn renderer(name: &str) -> Renderer {
        Renderer {
            udn: "uuid:1".into(),
            name: name.into(),
            address: "192.168.1.5:80".parse().unwrap(),
            transport: Service {
                control_url: String::new(),
                service_type: String::new(),
            },
            volume: None,
            sink: vec!["http-get:*:audio/mpeg:*".into()],
            sonos: None,
        }
    }

    #[test]
    fn answers_are_read_whatever_their_case() {
        let answer = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\n\
            Location: http://192.168.1.5:1400/d.xml\r\n\
            ST:urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
        assert_eq!(location(answer), Some("http://192.168.1.5:1400/d.xml"));
        assert_eq!(location(&answer.replace("MediaRenderer", "Basic")), None);
        assert_eq!(location("garbage"), None);
    }

    #[test]
    fn devices_come_change_and_go() {
        let (events, mut received) = mpsc::unbounded_channel();
        let state = SharedState::new(events);
        let mut missed = HashMap::new();
        let mut changes = move || std::iter::from_fn(|| received.try_recv().ok()).count();

        update(&state, vec![renderer("TV")], &mut missed);
        assert_eq!(changes(), 1);
        assert!(!state.devices.lock()["dlna:uuid:1"].has_video());
        update(&state, vec![renderer("TV")], &mut missed);
        assert_eq!(changes(), 0);
        update(&state, vec![renderer("Bedroom")], &mut missed);
        assert_eq!(changes(), 1);
        assert_eq!(state.devices.lock()["dlna:uuid:1"].name, "Bedroom");

        for _ in 1..MISSES {
            update(&state, Vec::new(), &mut missed);
        }
        assert_eq!(state.devices.lock().len(), 1);
        update(&state, Vec::new(), &mut missed);
        assert!(state.devices.lock().is_empty());
        assert_eq!(changes(), 1);
    }
}
