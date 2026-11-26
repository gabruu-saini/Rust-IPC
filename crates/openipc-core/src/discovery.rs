use std::net::Ipv4Addr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryProtocol {
    Onvif,
    Mdns,
    Majestic,
    Rtsp,
    TcpPort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryConfidence {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    pub host: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub is_openipc: bool,
    pub onvif_port: Option<u16>,
    pub http_port: Option<u16>,
    pub rtsp_port: Option<u16>,
    pub device_service_uri: Option<Url>,
    pub protocols: Vec<DiscoveryProtocol>,
    pub confidence: DiscoveryConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryOptions {
    pub timeout: Duration,
    pub enable_onvif_ws_discovery: bool,
    pub enable_mdns: bool,
    pub enable_subnet_sweep: bool,
    pub custom_ranges: Option<String>,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(3),
            enable_onvif_ws_discovery: true,
            enable_mdns: true,
            enable_subnet_sweep: false,
            custom_ranges: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpRangeParseError {
    Empty,
    Malformed,
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct IpBlock {
    first: u32,
    last: u32,
}

/// Hand-parsed IPv4 sweep range supporting CIDR, explicit `a-b`, shorthand `192.168.1.10-200`, and single hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpRange {
    blocks: Vec<IpBlock>,
    count: usize,
}

impl IpRange {
    pub const MAX_HOSTS: usize = 4096;

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn parse(text: &str) -> Result<Self, IpRangeParseError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(IpRangeParseError::Empty);
        }

        let mut blocks = Vec::new();
        for token in trimmed.split([',', ';', ' ', '\t', '\r', '\n']) {
            if token.is_empty() {
                continue;
            }
            blocks.push(Self::parse_token(token)?);
        }

        if blocks.is_empty() {
            return Err(IpRangeParseError::Empty);
        }

        let merged = Self::merge_blocks(blocks);
        let total: u64 = merged
            .iter()
            .map(|b| (b.last as u64) - (b.first as u64) + 1)
            .sum();
        if total > Self::MAX_HOSTS as u64 {
            return Err(IpRangeParseError::TooLarge);
        }

        Ok(Self {
            blocks: merged,
            count: total as usize,
        })
    }

    pub fn combine(ranges: &[IpRange]) -> Result<Self, IpRangeParseError> {
        let mut blocks = Vec::new();
        for r in ranges {
            blocks.extend_from_slice(&r.blocks);
        }
        if blocks.is_empty() {
            return Err(IpRangeParseError::Empty);
        }
        let merged = Self::merge_blocks(blocks);
        let total: u64 = merged
            .iter()
            .map(|b| (b.last as u64) - (b.first as u64) + 1)
            .sum();
        if total > Self::MAX_HOSTS as u64 {
            return Err(IpRangeParseError::TooLarge);
        }
        Ok(Self {
            blocks: merged,
            count: total as usize,
        })
    }

    pub fn hosts(&self) -> Vec<Ipv4Addr> {
        let mut out = Vec::with_capacity(self.count);
        for b in &self.blocks {
            let mut cur = b.first;
            loop {
                out.push(Ipv4Addr::from(cur));
                if cur == b.last {
                    break;
                }
                cur += 1;
            }
        }
        out
    }

    fn parse_token(token: &str) -> Result<IpBlock, IpRangeParseError> {
        if let Some((ip_s, prefix_s)) = token.split_once('/') {
            let base = Self::parse_dotted_quad(ip_s)?;
            let prefix: u32 = prefix_s.parse().map_err(|_| IpRangeParseError::Malformed)?;
            if prefix > 32 {
                return Err(IpRangeParseError::Malformed);
            }
            let mask = if prefix == 0 {
                0u32
            } else {
                !0u32 << (32 - prefix)
            };
            let net = base & mask;
            let bcast = net | !mask;
            // Drop network & broadcast for /30 and wider.
            if prefix <= 30 && bcast - net >= 2 {
                return Ok(IpBlock {
                    first: net + 1,
                    last: bcast - 1,
                });
            }
            return Ok(IpBlock {
                first: net,
                last: bcast,
            });
        }

        if let Some((start_s, end_s)) = token.split_once('-') {
            let first = Self::parse_dotted_quad(start_s)?;
            let last = if let Ok(last_octet) = end_s.parse::<u8>() {
                (first & 0xFFFF_FF00) | (last_octet as u32)
            } else {
                Self::parse_dotted_quad(end_s)?
            };
            if first > last {
                return Err(IpRangeParseError::Malformed);
            }
            return Ok(IpBlock { first, last });
        }

        let single = Self::parse_dotted_quad(token)?;
        Ok(IpBlock {
            first: single,
            last: single,
        })
    }

    fn parse_dotted_quad(s: &str) -> Result<u32, IpRangeParseError> {
        let mut parts = s.split('.');
        let a: u8 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or(IpRangeParseError::Malformed)?;
        let b: u8 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or(IpRangeParseError::Malformed)?;
        let c: u8 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or(IpRangeParseError::Malformed)?;
        let d: u8 = parts
            .next()
            .and_then(|p| p.parse().ok())
            .ok_or(IpRangeParseError::Malformed)?;
        if parts.next().is_some() {
            return Err(IpRangeParseError::Malformed);
        }
        Ok(u32::from_be_bytes([a, b, c, d]))
    }

    fn merge_blocks(mut blocks: Vec<IpBlock>) -> Vec<IpBlock> {
        blocks.sort_unstable();
        let mut merged: Vec<IpBlock> = Vec::with_capacity(blocks.len());
        for block in blocks {
            if let Some(prev) = merged.last_mut() {
                if block.first <= prev.last.saturating_add(1) {
                    prev.last = prev.last.max(block.last);
                    continue;
                }
            }
            merged.push(block);
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cidr_and_shorthand_ranges() {
        let r = IpRange::parse("192.168.1.0/24").unwrap();
        assert_eq!(r.count(), 254);

        let r2 = IpRange::parse("192.168.1.10-20, 192.168.1.15-25").unwrap();
        assert_eq!(r2.count(), 16);
        assert_eq!(r2.hosts().first(), Some(&Ipv4Addr::new(192, 168, 1, 10)));
        assert_eq!(r2.hosts().last(), Some(&Ipv4Addr::new(192, 168, 1, 25)));
    }

    #[test]
    fn rejects_excessive_ranges() {
        assert_eq!(
            IpRange::parse("10.0.0.0/16"),
            Err(IpRangeParseError::TooLarge)
        );
    }
}
