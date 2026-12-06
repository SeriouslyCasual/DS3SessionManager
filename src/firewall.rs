//! Windows Firewall rules that block one player's addresses (block
//! enforcement).
//!
//! # Technique
//!
//! E7 step 1 showed a firewall block on the endpoint carrying a player's
//! session ends it in about 17 s. This module adds and removes such rules
//! with `netsh advfirewall firewall`, which ships with Windows and is fast
//! (well under a second per rule, unlike PowerShell's `New-NetFirewallRule`).
//! A later step may switch to the COM API (`INetFwPolicy2`); the rule shape
//! stays the same.
//!
//! Safety rules:
//! - every rule carries the fixed name [`ENFORCE_RULE_NAME`], so one
//!   `netsh delete` removes them all, at exit and at start-up;
//! - rules name single addresses (and a port when given), never a range.
//!   The caller must not pass an endpoint another live peer uses.
//!
//! Needs administrator rights, like the monitor.

use anyhow::{Context, Result, bail};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::Command;

/// Name shared by every rule the monitor's block enforcement creates
/// (`enforce.rs`).
pub const ENFORCE_RULE_NAME: &str = "ds3sm-block";

/// One address to block: a whole host, or one UDP port on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Host(Ipv4Addr),
    Endpoint(SocketAddrV4),
}

impl std::str::FromStr for Target {
    type Err = String;
    /// `1.2.3.4` blocks the host, `1.2.3.4:27015` one UDP port on it.
    fn from_str(s: &str) -> Result<Self, String> {
        if let Ok(ep) = s.parse::<SocketAddrV4>() {
            return Ok(Target::Endpoint(ep));
        }
        s.parse::<Ipv4Addr>()
            .map(Target::Host)
            .map_err(|_| format!("not an IPv4 address or address:port: {s}"))
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Host(ip) => write!(f, "{ip}"),
            Target::Endpoint(ep) => write!(f, "{ep}"),
        }
    }
}

/// The `netsh` arguments for one block rule in one direction. Kept separate
/// from running `netsh` so the rule shape can be unit-tested.
fn add_args(name: &str, t: Target, inbound: bool) -> Vec<String> {
    let mut a = vec![
        "advfirewall".into(),
        "firewall".into(),
        "add".into(),
        "rule".into(),
        format!("name={name}"),
        format!("dir={}", if inbound { "in" } else { "out" }),
        "action=block".into(),
    ];
    a.extend(match_args(t));
    a
}

/// `protocol=UDP remoteip=... [remoteport=...]`: what one rule matches.
fn match_args(t: Target) -> Vec<String> {
    let (ip, port) = match t {
        Target::Host(ip) => (ip, None),
        Target::Endpoint(ep) => (*ep.ip(), Some(ep.port())),
    };
    let mut a = vec!["protocol=UDP".into(), format!("remoteip={ip}")];
    if let Some(p) = port {
        a.push(format!("remoteport={p}"));
    }
    a
}

/// The `netsh` arguments that delete the rules named `name` matching `t`
/// (both directions). `netsh` filters a delete by these fields, so one
/// target's rules go while the others stay.
fn delete_args(name: &str, t: Target) -> Vec<String> {
    let mut a: Vec<String> = ["advfirewall", "firewall", "delete", "rule"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.push(format!("name={name}"));
    a.extend(match_args(t));
    a
}

pub(crate) fn netsh(args: &[String]) -> Result<String> {
    let out = Command::new("netsh")
        .args(args)
        .output()
        .context("running netsh")?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!("netsh {} failed: {}", args.join(" "), text.trim());
    }
    Ok(text)
}

/// Block `t` in both directions (UDP), under `name`. All or nothing: if the
/// second rule fails, the first is removed again, so a failure never leaves
/// a one-way rule behind (or piles up copies when the caller retries).
pub fn block_named(name: &str, t: Target) -> Result<()> {
    netsh(&add_args(name, t, false))?;
    if let Err(e) = netsh(&add_args(name, t, true)) {
        unblock_named(name, t);
        return Err(e);
    }
    Ok(())
}

/// Whether a player's address may get a whole-host rule from block
/// enforcement. Private, loopback, link-local
/// and carrier-grade NAT addresses are skipped: a remote player's LAN
/// candidate (T2: Steam tries it first on every reconnect) can't be reached
/// from here anyway, but the same address on this PC's own network could be
/// the router or another PC. Virtual-LAN candidates (25/8, 26/8) are kept:
/// they are never on this network unless this PC runs the same adapter.
pub fn host_blockable(ip: Ipv4Addr) -> bool {
    crate::geo::is_virtual_lan(ip) || !crate::geo::is_non_public(ip.into())
}

/// Remove the rules named `name` for `t` only.
pub fn unblock_named(name: &str, t: Target) -> bool {
    netsh(&delete_args(name, t)).is_ok()
}

/// Remove every rule named `name`. Returns false if there were none.
pub fn remove_all_named(name: &str) -> bool {
    let args: Vec<String> = ["advfirewall", "firewall", "delete", "rule"]
        .iter()
        .map(|s| s.to_string())
        .chain([format!("name={name}")])
        .collect();
    // netsh exits non-zero when no rule matches, which is fine here.
    netsh(&args).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_as_host_or_endpoint() {
        assert_eq!(
            "192.0.2.7".parse::<Target>(),
            Ok(Target::Host(Ipv4Addr::new(192, 0, 2, 7)))
        );
        assert_eq!(
            "192.0.2.7:4380".parse::<Target>(),
            Ok(Target::Endpoint("192.0.2.7:4380".parse().unwrap()))
        );
        assert!("192.0.2.0/24".parse::<Target>().is_err());
    }

    #[test]
    fn rules_name_one_address_and_the_port_only_when_given() {
        let host = add_args(ENFORCE_RULE_NAME, "192.0.2.7".parse().unwrap(), true);
        assert!(host.contains(&"dir=in".to_string()));
        assert!(host.contains(&"remoteip=192.0.2.7".to_string()));
        assert!(!host.iter().any(|a| a.starts_with("remoteport=")));
        let ep = add_args(ENFORCE_RULE_NAME, "192.0.2.7:4380".parse().unwrap(), false);
        assert!(ep.contains(&"dir=out".to_string()));
        assert!(ep.contains(&"remoteport=4380".to_string()));
        assert!(ep.contains(&format!("name={ENFORCE_RULE_NAME}")));
    }

    #[test]
    fn lan_addresses_never_get_host_rules() {
        for s in [
            "192.168.1.1",
            "10.0.0.5",
            "172.16.3.4",
            "100.64.1.1",
            "127.0.0.1",
        ] {
            assert!(!host_blockable(s.parse().unwrap()), "{s}");
        }
        for s in ["198.51.100.9", "25.16.1.2", "26.5.6.7"] {
            assert!(host_blockable(s.parse().unwrap()), "{s}");
        }
    }

    #[test]
    fn one_targets_rules_can_be_deleted_alone() {
        let d = delete_args(ENFORCE_RULE_NAME, "192.0.2.7:4380".parse().unwrap());
        assert_eq!(d[2], "delete");
        assert!(d.contains(&"name=ds3sm-block".to_string()));
        assert!(d.contains(&"remoteip=192.0.2.7".to_string()));
        assert!(d.contains(&"remoteport=4380".to_string()));
        assert!(d.contains(&"protocol=UDP".to_string()));
        // No direction: both rules of the pair go.
        assert!(!d.iter().any(|a| a.starts_with("dir=")));
    }
}
