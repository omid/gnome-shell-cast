//! The control half of `UPnP`: small HTTP requests and SOAP calls to a device.

use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use roxmltree::Document;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Descriptions and replies are a few KB; anything huge is not `UPnP`.
const MAX_REPLY: u64 = 1 << 20;

/// A service of a device: where to send its actions, and its full type
/// (`urn:schemas-upnp-org:service:AVTransport:1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub control_url: String,
    pub service_type: String,
}

/// The device understood the request and declined it.
#[derive(Debug)]
pub struct UpnpError {
    pub code: u32,
    description: String,
}

impl fmt::Display for UpnpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "The device refused the request (")?;
        if !self.description.is_empty() {
            write!(f, "{}, ", self.description)?;
        }
        write!(f, "UPnP error {}).", self.code)
    }
}

impl std::error::Error for UpnpError {}

/// Devices are on the local network: no proxy, and no redirects elsewhere.
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .proxy(None)
        .build()
        .new_agent()
}

/// Keeps I/O errors recognisable, so the user sees a plain sentence for them.
fn network_error(error: ureq::Error) -> anyhow::Error {
    if matches!(error, ureq::Error::Timeout(_)) {
        return io::Error::from(io::ErrorKind::TimedOut).into();
    }
    if let ureq::Error::Io(e) = error {
        e.into()
    } else {
        anyhow!(error)
    }
}

pub fn get(url: &str) -> Result<String> {
    let mut reply = agent().get(url).call().map_err(network_error)?;
    if !reply.status().is_success() {
        return Err(anyhow!("{url} answered {}", reply.status()));
    }
    read(&mut reply)
}

fn read(reply: &mut ureq::http::Response<ureq::Body>) -> Result<String> {
    reply
        .body_mut()
        .with_config()
        .limit(MAX_REPLY)
        .lossy_utf8(true)
        .read_to_string()
        .map_err(network_error)
}

/// Calls `action` and returns its output arguments by name.
pub fn call(
    service: &Service,
    action: &str,
    arguments: &[(&str, &str)],
) -> Result<HashMap<String, String>> {
    let mut reply = agent()
        .post(&service.control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            format!("\"{}#{action}\"", service.service_type),
        )
        .send(envelope(&service.service_type, action, arguments))
        .map_err(network_error)?;
    let success = reply.status().is_success();
    let body = read(&mut reply)?;
    if success {
        parse_reply(&body, action)
    } else {
        Err(parse_fault(&body).map_or_else(
            || anyhow!("{action} failed: {}", reply.status()),
            Into::into,
        ))
    }
}

fn envelope(service_type: &str, action: &str, arguments: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (name, value) in arguments {
        let _ = write!(body, "<{name}>{}</{name}>", escape(value));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service_type}\">{body}</u:{action}></s:Body></s:Envelope>"
    )
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn parse_reply(xml: &str, action: &str) -> Result<HashMap<String, String>> {
    let document = Document::parse(xml).context("reading the reply of the device")?;
    let name = format!("{action}Response");
    let response = document
        .descendants()
        .find(|node| node.tag_name().name() == name)
        .ok_or_else(|| anyhow!("the reply to {action} has no {name}"))?;
    Ok(response
        .children()
        .filter(roxmltree::Node::is_element)
        .map(|node| {
            (
                node.tag_name().name().to_owned(),
                node.text().unwrap_or_default().to_owned(),
            )
        })
        .collect())
}

fn parse_fault(xml: &str) -> Option<UpnpError> {
    let document = Document::parse(xml).ok()?;
    let text = |name: &str| {
        document
            .descendants()
            .find(|node| node.tag_name().name() == name)
            .and_then(|node| node.text())
            .map(str::trim)
    };
    Some(UpnpError {
        code: text("errorCode")?.parse().ok()?,
        description: text("errorDescription").unwrap_or_default().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_escaped_and_come_back() {
        let sent = envelope(
            "urn:x:service:T:1",
            "Set",
            &[("Uri", "http://a/?b=1&c=<2>")],
        );
        let document = Document::parse(&sent).unwrap();
        let uri = document
            .descendants()
            .find(|n| n.tag_name().name() == "Uri")
            .unwrap();
        assert_eq!(uri.text(), Some("http://a/?b=1&c=<2>"));
    }

    #[test]
    fn reply_arguments_are_read_by_name() {
        let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
            <u:GetTransportInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
            <CurrentTransportState>PLAYING</CurrentTransportState><CurrentSpeed/>
            </u:GetTransportInfoResponse></s:Body></s:Envelope>"#;
        let reply = parse_reply(xml, "GetTransportInfo").unwrap();
        assert_eq!(reply["CurrentTransportState"], "PLAYING");
        assert_eq!(reply["CurrentSpeed"], "");
        assert!(parse_reply(xml, "GetVolume").is_err());
    }

    #[test]
    fn a_fault_names_the_reason() {
        let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
            <s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>
            <UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>714</errorCode>
            <errorDescription>Illegal MIME-type</errorDescription></UPnPError></detail>
            </s:Fault></s:Body></s:Envelope>"#;
        let fault = parse_fault(xml).unwrap();
        assert_eq!(fault.code, 714);
        assert_eq!(
            fault.to_string(),
            "The device refused the request (Illegal MIME-type, UPnP error 714)."
        );
        assert!(parse_fault("not xml").is_none());
    }
}
