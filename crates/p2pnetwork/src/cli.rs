//! Command-line flag parsing for the peer (tasks 1.2 and 1.3).
//!
//! Supported flags:
//! - `--connect <addr>`: dial this peer on start-up (repeatable);
//!   `<addr>` is either a bare node id or `<node-id>@<host:port>`.
//! - `--no-mdns`: disable LAN discovery via mDNS.
//!
//! Unknown arguments are ignored so the flags can coexist with Tauri's own.

use anyhow::Result;

use crate::connect::parse_connect_addr;
use crate::peer::PeerConfig;

/// Parse peer-related flags out of the full process argument list.
pub fn parse_peer_args<I, S>(args: I) -> Result<PeerConfig>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut connect_addrs = Vec::new();
    let mut mdns = true;

    let mut args = args.into_iter().skip(1); // skip program name
    while let Some(arg) = args.next() {
        match arg.as_ref() {
            "--no-mdns" => mdns = false,
            "--connect" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--connect requires an address argument"))?;
                connect_addrs.push(parse_connect_addr(value.as_ref())?);
            }
            other => {
                // Also accept `--connect=<addr>`.
                if let Some(value) = other.strip_prefix("--connect=") {
                    connect_addrs.push(parse_connect_addr(value)?);
                }
                // Unknown args (including Tauri's) are ignored.
            }
        }
    }

    Ok(PeerConfig {
        connect_addrs,
        mdns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_defaults() {
        let cfg = parse_peer_args(["copeer"]).unwrap();
        assert!(cfg.mdns);
        assert!(cfg.connect_addrs.is_empty());
    }

    #[test]
    fn test_no_mdns() {
        let cfg = parse_peer_args(["copeer", "--no-mdns"]).unwrap();
        assert!(!cfg.mdns);
    }

    #[test]
    fn test_connect_flag() {
        let id = iroh::SecretKey::generate().public();
        let cfg = parse_peer_args(["copeer", "--connect", &format!("{id}@127.0.0.1:7777")]).unwrap();
        assert_eq!(cfg.connect_addrs.len(), 1);
        assert_eq!(cfg.connect_addrs[0].id, id);
    }

    #[test]
    fn test_connect_equals_form() {
        let id = iroh::SecretKey::generate().public();
        let cfg = parse_peer_args(["copeer", &format!("--connect={id}")]).unwrap();
        assert_eq!(cfg.connect_addrs.len(), 1);
    }

    #[test]
    fn test_connect_missing_value() {
        assert!(parse_peer_args(["copeer", "--connect"]).is_err());
    }

    #[test]
    fn test_unknown_args_ignored() {
        let cfg = parse_peer_args(["copeer", "--something-else", "value"]).unwrap();
        assert!(cfg.mdns);
    }
}