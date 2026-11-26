use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use openipc_core::discovery::{
    DiscoveredDevice, DiscoveryConfidence, DiscoveryOptions, DiscoveryProtocol, IpRange,
};
use openipc_core::traits::{DiscoverySource, MajesticClient};
use openipc_core::CoreResult;
use roxmltree::Document;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Semaphore;
use url::Url;
use uuid::Uuid;

use crate::majestic::MajesticHttpClient;
use crate::onvif::OnvifHttpFingerprint;

/// WS-Discovery multicast source (`239.255.255.250:3702`).
pub struct WsDiscoverySource;

impl WsDiscoverySource {
    fn build_probe(message_id: Uuid) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <e:Envelope xmlns:e=\"http://www.w3.org/2003/05/soap-envelope\" \
             xmlns:w=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
             xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" \
             xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\">\
             <e:Header>\
             <w:MessageID>uuid:{message_id}</w:MessageID>\
             <w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>\
             <w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action>\
             </e:Header>\
             <e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body>\
             </e:Envelope>"
        )
    }

    pub fn parse_probe_match(xml: &str) -> Option<DiscoveredDevice> {
        let doc = Document::parse(xml).ok()?;
        let xaddrs_text = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "XAddrs")
            .and_then(|n| n.text())?;
        let first_url = xaddrs_text
            .split_whitespace()
            .find_map(|tok| Url::parse(tok).ok())?;
        let host = first_url.host_str()?.to_string();
        let onvif_port = first_url.port_or_known_default();

        let scopes_text = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "Scopes")
            .and_then(|n| n.text())
            .unwrap_or("");
        let mut name = None;
        let mut model = None;
        for scope in scopes_text.split_whitespace() {
            if let Some(v) = scope.strip_prefix("onvif://www.onvif.org/name/") {
                name = Some(percent_decode(v));
            } else if let Some(v) = scope.strip_prefix("onvif://www.onvif.org/hardware/") {
                model = Some(percent_decode(v));
            }
        }
        let is_openipc = scopes_text.to_ascii_lowercase().contains("openipc")
            || model
                .as_deref()
                .map(|m| m.to_ascii_lowercase().contains("openipc"))
                .unwrap_or(false);

        Some(DiscoveredDevice {
            host,
            name,
            model,
            is_openipc,
            onvif_port,
            http_port: None,
            rtsp_port: None,
            device_service_uri: Some(first_url),
            protocols: vec![DiscoveryProtocol::Onvif],
            confidence: DiscoveryConfidence::High,
        })
    }
}

#[async_trait]
impl DiscoverySource for WsDiscoverySource {
    fn name(&self) -> &'static str {
        "ws-discovery"
    }

    async fn scan(&self, options: &DiscoveryOptions) -> CoreResult<Vec<DiscoveredDevice>> {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
            return Ok(Vec::new());
        };
        let target: SocketAddr = "239.255.255.250:3702".parse().unwrap();
        let probe = Self::build_probe(Uuid::new_v4());
        if sock.send_to(probe.as_bytes(), target).await.is_err() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let deadline = tokio::time::Instant::now() + options.timeout;

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let rem = deadline - now;
            match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, _))) => {
                    let xml = String::from_utf8_lossy(&buf[..n]);
                    if let Some(dev) = Self::parse_probe_match(&xml) {
                        results.push(dev);
                    }
                }
                _ => break,
            }
        }
        Ok(results)
    }
}

/// Passive mDNS discovery source (`224.0.0.251:5353`) querying `_rtsp._tcp.local`,
/// `_http._tcp.local`, and `_onvif._tcp.local` with the QU (unicast response) bit.
pub struct MdnsDiscoverySource;

impl MdnsDiscoverySource {
    const SERVICES: [&'static str; 3] =
        ["_rtsp._tcp.local", "_http._tcp.local", "_onvif._tcp.local"];

    pub fn build_query(services: &[&str]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(96);
        buf.extend_from_slice(&[0, 0, 0, 0]); // id=0, flags=0
        buf.extend_from_slice(&(services.len() as u16).to_be_bytes());
        buf.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        for svc in services {
            for label in svc.split('.') {
                let bytes = label.as_bytes();
                buf.push(bytes.len() as u8);
                buf.extend_from_slice(bytes);
            }
            buf.push(0);
            buf.extend_from_slice(&12u16.to_be_bytes()); // PTR
            buf.extend_from_slice(&0x8001u16.to_be_bytes()); // QU + IN
        }
        buf
    }

    pub fn parse_response(msg: &[u8], remote_ip: IpAddr) -> Option<DiscoveredDevice> {
        if msg.len() < 12 {
            return None;
        }
        let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
        let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
        let ns = u16::from_be_bytes([msg[8], msg[9]]) as usize;
        let ar = u16::from_be_bytes([msg[10], msg[11]]) as usize;

        let mut offset = 12usize;
        for _ in 0..qd {
            Self::skip_name(msg, &mut offset)?;
            offset = offset.checked_add(4)?;
            if offset > msg.len() {
                return None;
            }
        }

        let mut ipv4: Option<Ipv4Addr> = None;
        let mut port: Option<u16> = None;
        let mut name: Option<String> = None;
        let mut is_openipc = false;
        let mut protocols = vec![DiscoveryProtocol::Mdns];

        for _ in 0..(an + ns + ar) {
            if offset >= msg.len() {
                break;
            }
            let rr_name = Self::read_name(msg, &mut offset)?;
            if offset + 10 > msg.len() {
                break;
            }
            let rtype = u16::from_be_bytes([msg[offset], msg[offset + 1]]);
            let rdlength = u16::from_be_bytes([msg[offset + 8], msg[offset + 9]]) as usize;
            offset += 10;
            if offset + rdlength > msg.len() {
                break;
            }
            let rdata = &msg[offset..offset + rdlength];
            match rtype {
                1 if rdlength == 4 => {
                    ipv4 = Some(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
                }
                12 => {
                    let mut p = offset;
                    if let Some(ptr) = Self::read_name(msg, &mut p) {
                        if let Some(instance) = ptr.split('.').next() {
                            if !instance.is_empty() && !instance.starts_with('_') {
                                name = Some(instance.to_string());
                            }
                        }
                        if ptr.to_ascii_lowercase().contains("openipc") {
                            is_openipc = true;
                        }
                        if ptr.contains("_rtsp.") && !protocols.contains(&DiscoveryProtocol::Rtsp) {
                            protocols.push(DiscoveryProtocol::Rtsp);
                        }
                        if ptr.contains("_onvif.") && !protocols.contains(&DiscoveryProtocol::Onvif)
                        {
                            protocols.push(DiscoveryProtocol::Onvif);
                        }
                    }
                }
                33 if rdlength >= 6 => {
                    port = Some(u16::from_be_bytes([rdata[4], rdata[5]]));
                    if rr_name.contains("_rtsp.") && !protocols.contains(&DiscoveryProtocol::Rtsp) {
                        protocols.push(DiscoveryProtocol::Rtsp);
                    }
                }
                16 => {
                    let txt = String::from_utf8_lossy(rdata).to_ascii_lowercase();
                    if txt.contains("openipc") || txt.contains("majestic") {
                        is_openipc = true;
                    }
                }
                _ => {}
            }
            offset += rdlength;
        }

        let host = ipv4
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| remote_ip.to_string());

        Some(DiscoveredDevice {
            host,
            name,
            model: None,
            is_openipc,
            onvif_port: None,
            http_port: if protocols.contains(&DiscoveryProtocol::Mdns) && port != Some(554) {
                port
            } else {
                None
            },
            rtsp_port: if protocols.contains(&DiscoveryProtocol::Rtsp) {
                port.or(Some(554))
            } else {
                None
            },
            device_service_uri: None,
            protocols,
            confidence: if is_openipc {
                DiscoveryConfidence::High
            } else {
                DiscoveryConfidence::Medium
            },
        })
    }

    fn skip_name(msg: &[u8], offset: &mut usize) -> Option<()> {
        let _ = Self::read_name(msg, offset)?;
        Some(())
    }

    fn read_name(msg: &[u8], offset: &mut usize) -> Option<String> {
        let mut labels = Vec::new();
        let mut pos = *offset;
        let mut jumped = false;
        let mut jumps = 0;

        loop {
            if pos >= msg.len() || jumps > 16 {
                return None;
            }
            let len = msg[pos];
            if len == 0 {
                if !jumped {
                    *offset = pos + 1;
                }
                break;
            }
            if (len & 0xC0) == 0xC0 {
                if pos + 1 >= msg.len() {
                    return None;
                }
                let ptr = (((len & 0x3F) as usize) << 8) | (msg[pos + 1] as usize);
                if !jumped {
                    *offset = pos + 2;
                    jumped = true;
                }
                pos = ptr;
                jumps += 1;
                continue;
            }
            let end = pos + 1 + (len as usize);
            if end > msg.len() {
                return None;
            }
            labels.push(String::from_utf8_lossy(&msg[pos + 1..end]).to_string());
            pos = end;
        }

        Some(labels.join("."))
    }
}

#[async_trait]
impl DiscoverySource for MdnsDiscoverySource {
    fn name(&self) -> &'static str {
        "mDNS"
    }

    async fn scan(&self, options: &DiscoveryOptions) -> CoreResult<Vec<DiscoveredDevice>> {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
            return Ok(Vec::new());
        };
        let target: SocketAddr = "224.0.0.251:5353".parse().unwrap();
        let query = Self::build_query(&Self::SERVICES);
        if sock.send_to(&query, target).await.is_err() {
            return Ok(Vec::new());
        }

        let mut results = Vec::new();
        let mut buf = vec![0u8; 8192];
        let deadline = tokio::time::Instant::now() + options.timeout;

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    if let Some(dev) = Self::parse_response(&buf[..n], from.ip()) {
                        results.push(dev);
                    }
                }
                _ => break,
            }
        }
        Ok(results)
    }
}

/// Active TCP + OpenIPC Majestic / ONVIF HTTP fingerprint sweep across local LAN subnets or user ranges.
pub struct SubnetSweepDiscoverySource {
    majestic: MajesticHttpClient,
    onvif_fp: OnvifHttpFingerprint,
}

impl Default for SubnetSweepDiscoverySource {
    fn default() -> Self {
        Self::new()
    }
}

impl SubnetSweepDiscoverySource {
    pub fn new() -> Self {
        Self {
            majestic: MajesticHttpClient::new(),
            onvif_fp: OnvifHttpFingerprint::new(),
        }
    }

    pub fn local_ipv4_subnets() -> Vec<IpRange> {
        let Ok(ifaces) = if_addrs::get_if_addrs() else {
            return Vec::new();
        };
        let mut ranges = Vec::new();
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let if_addrs::IfAddr::V4(v4) = iface.addr {
                let ip = v4.ip;
                let octets = ip.octets();
                // Limit auto sweep to /24 around each non-loopback NIC.
                let cidr = format!("{}.{}.{}.0/24", octets[0], octets[1], octets[2]);
                if let Ok(r) = IpRange::parse(&cidr) {
                    ranges.push(r);
                }
            }
        }
        ranges
    }

    async fn check_port(ip: Ipv4Addr, port: u16) -> bool {
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
        matches!(
            tokio::time::timeout(Duration::from_millis(350), TcpStream::connect(addr)).await,
            Ok(Ok(_))
        )
    }
}

#[async_trait]
impl DiscoverySource for SubnetSweepDiscoverySource {
    fn name(&self) -> &'static str {
        "subnet-sweep"
    }

    async fn scan(&self, options: &DiscoveryOptions) -> CoreResult<Vec<DiscoveredDevice>> {
        if !options.enable_subnet_sweep {
            return Ok(Vec::new());
        }

        let range = if let Some(custom) = options
            .custom_ranges
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            IpRange::parse(custom).ok()
        } else {
            let locals = Self::local_ipv4_subnets();
            if locals.is_empty() {
                None
            } else {
                IpRange::combine(&locals).ok()
            }
        };

        let Some(range) = range else {
            return Ok(Vec::new());
        };

        let sem = Arc::new(Semaphore::new(64));
        let mut handles = Vec::new();

        for ip in range.hosts() {
            let sem = sem.clone();
            let majestic = self.majestic.clone();
            let onvif_fp = self.onvif_fp.clone();
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire().await.ok()?;
                let p554 = Self::check_port(ip, 554).await;
                let p80 = Self::check_port(ip, 80).await;
                let p8080 = if !p80 {
                    Self::check_port(ip, 8080).await
                } else {
                    false
                };
                let p8899 = Self::check_port(ip, 8899).await;

                if !p554 && !p80 && !p8080 && !p8899 {
                    return None;
                }

                let host = ip.to_string();
                let http_port = if p80 {
                    Some(80)
                } else if p8080 {
                    Some(8080)
                } else {
                    None
                };

                let mut protocols = Vec::new();
                if p554 {
                    protocols.push(DiscoveryProtocol::Rtsp);
                }
                let mut is_openipc = false;
                let mut name = None;
                let mut model = None;
                let mut onvif_port = None;
                let mut device_service_uri = None;

                if let Some(hp) = http_port {
                    if let Ok(ep) = MajesticHttpClient::build_endpoint(&host, hp, None) {
                        if majestic.ping(&ep).await {
                            is_openipc = true;
                            protocols.push(DiscoveryProtocol::Majestic);
                            if let Ok(info) = majestic.get_info(&ep).await {
                                model = info.model.or(info.chip_model);
                                if is_openipc {
                                    name = Some(format!("OpenIPC ({host})"));
                                }
                            }
                        }
                    }
                    if let Some(uri) = onvif_fp.probe(&host, hp).await {
                        onvif_port = Some(hp);
                        device_service_uri = Some(uri);
                        protocols.push(DiscoveryProtocol::Onvif);
                    }
                }

                if device_service_uri.is_none() && p8899 {
                    if let Some(uri) = onvif_fp.probe(&host, 8899).await {
                        onvif_port = Some(8899);
                        device_service_uri = Some(uri);
                        protocols.push(DiscoveryProtocol::Onvif);
                    }
                }

                if protocols.is_empty() {
                    return None;
                }

                let confidence = if is_openipc || onvif_port.is_some() {
                    DiscoveryConfidence::High
                } else if p554 {
                    DiscoveryConfidence::Medium
                } else {
                    DiscoveryConfidence::Low
                };

                Some(DiscoveredDevice {
                    host,
                    name,
                    model,
                    is_openipc,
                    onvif_port,
                    http_port,
                    rtsp_port: p554.then_some(554),
                    device_service_uri,
                    protocols,
                    confidence,
                })
            }));
        }

        let mut out = Vec::new();
        for h in handles {
            if let Ok(Some(dev)) = h.await {
                out.push(dev);
            }
        }
        Ok(out)
    }
}

/// Runs enabled discovery sources concurrently and merges results by host IP.
pub struct DiscoveryAggregator {
    ws: WsDiscoverySource,
    mdns: MdnsDiscoverySource,
    sweep: SubnetSweepDiscoverySource,
}

impl Default for DiscoveryAggregator {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveryAggregator {
    pub fn new() -> Self {
        Self {
            ws: WsDiscoverySource,
            mdns: MdnsDiscoverySource,
            sweep: SubnetSweepDiscoverySource::new(),
        }
    }

    pub async fn scan(&self, options: &DiscoveryOptions) -> Vec<DiscoveredDevice> {
        let ws_fut = async {
            if options.enable_onvif_ws_discovery {
                self.ws.scan(options).await.unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        let mdns_fut = async {
            if options.enable_mdns {
                self.mdns.scan(options).await.unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        let sweep_fut = async {
            if options.enable_subnet_sweep {
                self.sweep.scan(options).await.unwrap_or_default()
            } else {
                Vec::new()
            }
        };

        let (ws_res, mdns_res, sweep_res) = tokio::join!(ws_fut, mdns_fut, sweep_fut);
        Self::merge(
            ws_res
                .into_iter()
                .chain(mdns_res)
                .chain(sweep_res)
                .collect(),
        )
    }

    pub fn merge(devices: Vec<DiscoveredDevice>) -> Vec<DiscoveredDevice> {
        let mut by_host: BTreeMap<String, DiscoveredDevice> = BTreeMap::new();
        for dev in devices {
            by_host
                .entry(dev.host.clone())
                .and_modify(|existing| {
                    if existing.name.is_none() {
                        existing.name = dev.name.clone();
                    }
                    if existing.model.is_none() {
                        existing.model = dev.model.clone();
                    }
                    existing.is_openipc |= dev.is_openipc;
                    existing.onvif_port = existing.onvif_port.or(dev.onvif_port);
                    existing.http_port = existing.http_port.or(dev.http_port);
                    existing.rtsp_port = existing.rtsp_port.or(dev.rtsp_port);
                    if existing.device_service_uri.is_none() {
                        existing.device_service_uri = dev.device_service_uri.clone();
                    }
                    for p in &dev.protocols {
                        if !existing.protocols.contains(p) {
                            existing.protocols.push(*p);
                        }
                    }
                    existing.confidence = existing.confidence.max(dev.confidence);
                })
                .or_insert(dev);
        }
        let mut list: Vec<DiscoveredDevice> = by_host.into_values().collect();
        list.sort_by(|a, b| {
            b.confidence
                .cmp(&a.confidence)
                .then(b.is_openipc.cmp(&a.is_openipc))
                .then(a.host.cmp(&b.host))
        });
        list
    }
}

fn percent_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(val as char);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ws_discovery_probe_match() {
        let xml = r#"
        <e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope"
                    xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery">
          <e:Body>
            <d:ProbeMatches>
              <d:ProbeMatch>
                <d:Scopes>onvif://www.onvif.org/name/OpenIPC%20Front onvif://www.onvif.org/hardware/gk7205v200</d:Scopes>
                <d:XAddrs>http://192.168.1.44:80/onvif/device_service</d:XAddrs>
              </d:ProbeMatch>
            </d:ProbeMatches>
          </e:Body>
        </e:Envelope>"#;
        let dev = WsDiscoverySource::parse_probe_match(xml).unwrap();
        assert_eq!(dev.host, "192.168.1.44");
        assert_eq!(dev.name.as_deref(), Some("OpenIPC Front"));
        assert_eq!(dev.model.as_deref(), Some("gk7205v200"));
        assert!(dev.is_openipc);
        assert_eq!(dev.onvif_port, Some(80));
    }

    #[test]
    fn merges_duplicate_discovered_hosts() {
        let a = DiscoveredDevice {
            host: "192.168.1.20".into(),
            name: None,
            model: None,
            is_openipc: false,
            onvif_port: None,
            http_port: Some(80),
            rtsp_port: Some(554),
            device_service_uri: None,
            protocols: vec![DiscoveryProtocol::Rtsp],
            confidence: DiscoveryConfidence::Medium,
        };
        let b = DiscoveredDevice {
            host: "192.168.1.20".into(),
            name: Some("Porch".into()),
            model: Some("OpenIPC".into()),
            is_openipc: true,
            onvif_port: Some(80),
            http_port: None,
            rtsp_port: None,
            device_service_uri: Some(
                Url::parse("http://192.168.1.20/onvif/device_service").unwrap(),
            ),
            protocols: vec![DiscoveryProtocol::Onvif, DiscoveryProtocol::Majestic],
            confidence: DiscoveryConfidence::High,
        };
        let merged = DiscoveryAggregator::merge(vec![a, b]);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].is_openipc);
        assert_eq!(merged[0].confidence, DiscoveryConfidence::High);
        assert_eq!(merged[0].protocols.len(), 3);
    }
}
