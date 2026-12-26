//! What a media renderer is and can do, read from its device description.

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result, anyhow};
use log::debug;
use roxmltree::{Document, Node};

use super::soap::{self, Service};

/// The volume range when the device does not state one.
const DEFAULT_MAX_VOLUME: u16 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renderer {
    /// The device's UDN (`uuid:...`), stable across restarts and addresses.
    pub udn: String,
    pub name: String,
    pub address: SocketAddr,
    pub transport: Service,
    pub volume: Option<Volume>,
    /// The protocol infos it plays (`http-get:*:audio/mpeg:*`); empty if unknown.
    pub sink: Vec<String>,
    /// Set for Sonos players, which play in groups.
    pub sonos: Option<Sonos>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub service: Service,
    pub max: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sonos {
    /// The player's id in the topology (`RINCON_...`).
    pub player: String,
    topology: Service,
}

/// One player in the topology of a Sonos household.
#[derive(Debug, PartialEq, Eq)]
struct Member {
    room: String,
    /// The second speaker of a stereo pair, a subwoofer, ...
    hidden: bool,
    /// Description URL of the player that plays for the whole group.
    coordinator: String,
}

impl Renderer {
    /// Reads the renderer described at `location`. `Ok(None)` if there is none,
    /// or if it should not be offered on its own.
    pub fn load(location: &str) -> Result<Option<Self>> {
        let xml = soap::get(location)?;
        let Some((mut renderer, manager, volume_description)) = parse(&xml, location)? else {
            return Ok(None);
        };

        if let Some(manager) = manager {
            match soap::call(&manager, "GetProtocolInfo", &[]) {
                Ok(reply) => {
                    renderer.sink = split_protocols(reply.get("Sink").map_or("", String::as_str));
                }
                Err(e) => debug!("{}: no protocol info: {e:#}", renderer.name),
            }
        }
        if let (Some(volume), Some(url)) = (renderer.volume.as_mut(), volume_description)
            && let Some(max) = soap::get(&url).ok().and_then(|xml| max_volume(&xml))
        {
            volume.max = max;
        }
        if let Some(member) = renderer.sonos.as_ref().and_then(Sonos::member) {
            if member.hidden {
                return Ok(None);
            }
            renderer.name = member.room;
        }
        Ok(Some(renderer))
    }

    /// The renderer that has to be told to play: the coordinator for a grouped
    /// Sonos player, otherwise the renderer itself.
    pub fn player(&self) -> Self {
        self.sonos
            .as_ref()
            .and_then(Sonos::member)
            .and_then(|member| {
                soap::get(&member.coordinator)
                    .ok()
                    .zip(Some(member.coordinator))
            })
            .and_then(|(xml, location)| parse(&xml, &location).ok().flatten())
            .map_or_else(|| self.clone(), |(coordinator, ..)| coordinator)
    }
}

impl Sonos {
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            player: "RINCON_A".into(),
            topology: Service {
                control_url: String::new(),
                service_type: String::new(),
            },
        }
    }

    fn member(&self) -> Option<Member> {
        let reply = soap::call(&self.topology, "GetZoneGroupState", &[])
            .inspect_err(|e| debug!("{}: no Sonos topology: {e:#}", self.player))
            .ok()?;
        find_member(reply.get("ZoneGroupState")?, &self.player)
    }
}

fn find_member(topology: &str, player: &str) -> Option<Member> {
    let document = Document::parse(topology).ok()?;
    let by_id = |id: &str| {
        document
            .descendants()
            .find(|n| n.tag_name().name() == "ZoneGroupMember" && n.attribute("UUID") == Some(id))
    };
    let member = by_id(player)?;
    let coordinator = by_id(member.parent()?.attribute("Coordinator")?)?;
    Some(Member {
        room: member.attribute("ZoneName")?.to_owned(),
        hidden: member.attribute("Invisible") == Some("1"),
        coordinator: coordinator.attribute("Location")?.to_owned(),
    })
}

/// The renderer in a description, its `ConnectionManager`, and the URL of the
/// description of its `RenderingControl`.
type Parsed = (Renderer, Option<Service>, Option<String>);

fn parse(xml: &str, location: &str) -> Result<Option<Parsed>> {
    let address = host_of(location)?;
    let document = Document::parse(xml).context("reading the device description")?;
    // The renderer can be the root device or, like on a Sonos, inside of it.
    let Some(device) = document.descendants().find(|n| {
        n.tag_name().name() == "device"
            && child(*n, "deviceType").is_some_and(|t| t.contains(":device:MediaRenderer:"))
    }) else {
        return Ok(None);
    };
    let base = document
        .descendants()
        .find(|n| n.tag_name().name() == "URLBase")
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|base| host_of(base).is_ok_and(|host| host.ip() == address.ip()))
        .unwrap_or(location);

    // A description may only point back to the device that sent it.
    let url = |service: Node<'_, '_>, tag: &str| {
        let url = join(base, child(service, tag)?);
        host_of(&url)
            .is_ok_and(|host| host.ip() == address.ip())
            .then_some(url)
    };
    let find = |root: Node<'_, '_>, name: &str| {
        let service = root.descendants().find(|n| {
            n.tag_name().name() == "service"
                && child(*n, "serviceType")
                    .is_some_and(|t| t.contains(&format!(":service:{name}:")))
        })?;
        Some((
            Service {
                control_url: url(service, "controlURL")?,
                service_type: child(service, "serviceType")?.to_owned(),
            },
            url(service, "SCPDURL"),
        ))
    };

    let Some((transport, _)) = find(device, "AVTransport") else {
        return Ok(None);
    };
    let (volume, volume_description) = find(device, "RenderingControl").unzip();
    let udn = child(device, "UDN").ok_or_else(|| anyhow!("the renderer has no UDN"))?;
    let player = udn.trim_start_matches("uuid:").trim_end_matches("_MR");
    let sonos = find(document.root(), "ZoneGroupTopology")
        .filter(|_| player.starts_with("RINCON_"))
        .map(|(topology, _)| Sonos {
            player: player.to_owned(),
            topology,
        });

    Ok(Some((
        Renderer {
            udn: udn.to_owned(),
            name: child(device, "friendlyName")
                .filter(|name| !name.is_empty())
                .unwrap_or("Media renderer")
                .to_owned(),
            address,
            transport,
            volume: volume.map(|service| Volume {
                service,
                max: DEFAULT_MAX_VOLUME,
            }),
            sink: Vec::new(),
            sonos,
        },
        find(device, "ConnectionManager").map(|(service, _)| service),
        volume_description.flatten(),
    )))
}

fn child<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| n.tag_name().name() == name)
        .map(|n| n.text().unwrap_or_default().trim())
}

fn max_volume(xml: &str) -> Option<u16> {
    let document = Document::parse(xml).ok()?;
    document
        .descendants()
        .filter(|n| n.tag_name().name() == "stateVariable")
        .find(|n| child(*n, "name") == Some("Volume"))?
        .descendants()
        .find(|n| n.tag_name().name() == "maximum")?
        .text()?
        .trim()
        .parse()
        .ok()
        .filter(|max| *max > 0)
}

/// Splits a comma-separated list of protocol infos; a comma inside of an entry
/// is escaped with a backslash.
fn split_protocols(list: &str) -> Vec<String> {
    list.replace("\\,", "\0")
        .split(',')
        .map(|entry| entry.trim().replace('\0', ","))
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// The address in an `http://` URL. Devices state their address, not a name.
pub fn host_of(url: &str) -> Result<SocketAddr> {
    let host = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .ok_or_else(|| anyhow!("not an http URL: {url}"))?;
    host.parse()
        .or_else(|_| host.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 80)))
        .with_context(|| format!("no address in {url}"))
}

fn join(base: &str, path: &str) -> String {
    if path.starts_with("http://") {
        return path.to_owned();
    }
    let after_scheme = base.strip_prefix("http://").unwrap_or(base);
    let (host, directory) = after_scheme
        .split_once('/')
        .map_or((after_scheme, ""), |(host, file)| {
            (host, file.rsplit_once('/').map_or("", |(dir, _)| dir))
        });
    if path.starts_with('/') {
        format!("http://{host}{path}")
    } else if directory.is_empty() {
        format!("http://{host}/{path}")
    } else {
        format!("http://{host}/{directory}/{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TV: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0"><device>
<deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<friendlyName>Living &amp; dining TV</friendlyName><UDN>uuid:tv-1</UDN>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
<SCPDURL>rc.xml</SCPDURL><controlURL>/upnp/rc</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType>
<SCPDURL>/cm.xml</SCPDURL><controlURL>http://192.168.1.9:80/elsewhere</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
<SCPDURL>/av.xml</SCPDURL><controlURL>control/av</controlURL></service>
</serviceList></device></root>"#;

    const TOPOLOGY: &str = r#"<ZoneGroupState><ZoneGroups>
<ZoneGroup Coordinator="RINCON_A" ID="RINCON_A:1">
<ZoneGroupMember UUID="RINCON_B" Location="http://10.0.0.2:1400/d.xml" ZoneName="Dining room" Invisible="1"/>
<ZoneGroupMember UUID="RINCON_A" Location="http://10.0.0.1:1400/d.xml" ZoneName="Dining room"/>
<ZoneGroupMember UUID="RINCON_C" Location="http://10.0.0.3:1400/d.xml" ZoneName="Kitchen"/>
</ZoneGroup></ZoneGroups></ZoneGroupState>"#;

    #[test]
    fn a_description_yields_the_renderer() {
        let (tv, manager, scpd) = parse(TV, "http://192.168.1.5:7676/desc/tv.xml")
            .unwrap()
            .unwrap();
        assert_eq!(tv.name, "Living & dining TV");
        assert_eq!(tv.udn, "uuid:tv-1");
        assert_eq!(tv.address.to_string(), "192.168.1.5:7676");
        assert_eq!(
            tv.transport.control_url,
            "http://192.168.1.5:7676/desc/control/av"
        );
        assert_eq!(
            tv.volume.unwrap().service.control_url,
            "http://192.168.1.5:7676/upnp/rc"
        );
        assert_eq!(scpd.unwrap(), "http://192.168.1.5:7676/desc/rc.xml");
        assert!(tv.sonos.is_none());
        // A control URL on another host is not used.
        assert!(manager.is_none());
    }

    #[test]
    fn other_devices_are_skipped() {
        let server = TV.replace("MediaRenderer", "MediaServer");
        assert!(
            parse(&server, "http://192.168.1.5/d.xml")
                .unwrap()
                .is_none()
        );
        assert!(parse("<html>", "http://192.168.1.5/d.xml").is_err());
        assert!(parse(TV, "https://192.168.1.5/d.xml").is_err());
    }

    #[test]
    fn a_grouped_sonos_player_leads_to_its_coordinator() {
        let kitchen = find_member(TOPOLOGY, "RINCON_C").unwrap();
        assert_eq!(kitchen.room, "Kitchen");
        assert!(!kitchen.hidden);
        assert_eq!(kitchen.coordinator, "http://10.0.0.1:1400/d.xml");
        assert!(find_member(TOPOLOGY, "RINCON_B").unwrap().hidden);
        assert_eq!(find_member(TOPOLOGY, "RINCON_X"), None);
    }

    #[test]
    fn protocol_lists_keep_escaped_commas() {
        assert_eq!(
            split_protocols(r"http-get:*:audio/mpeg:*, http-get:*:video/mpeg:A\,B,"),
            ["http-get:*:audio/mpeg:*", "http-get:*:video/mpeg:A,B"]
        );
        assert_eq!(split_protocols(""), Vec::<String>::new());
    }

    #[test]
    fn volume_range_comes_from_the_service_description() {
        let xml = "<scpd><serviceStateTable><stateVariable><name>Volume</name>\
            <allowedValueRange><minimum>0</minimum><maximum>63</maximum></allowedValueRange>\
            </stateVariable></serviceStateTable></scpd>";
        assert_eq!(max_volume(xml), Some(63));
        assert_eq!(max_volume("<scpd/>"), None);
    }

    #[test]
    fn urls_are_joined_like_a_browser_does() {
        assert_eq!(join("http://1.2.3.4:80", "a"), "http://1.2.3.4:80/a");
        assert_eq!(join("http://1.2.3.4/x/y.xml", "/a"), "http://1.2.3.4/a");
        assert_eq!(join("http://1.2.3.4/x/y.xml", "a"), "http://1.2.3.4/x/a");
    }
}
