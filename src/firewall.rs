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
//! - a player's rules name single addresses (and a port when given), never
//!   a range. The caller must not pass an endpoint another live peer uses;
//! - the leave's rules ([`LEAVE_RULE_NAME`], [`LEAVE_CMD_RULE_NAME`]) name
//!   a program and no address, under their own names: all of its UDP, and
//!   its TCP except to Steam's own service ports (the one port list).
//!
//! Needs administrator rights, like the monitor.

use anyhow::{Context, Result, bail};
use std::net::{Ipv4Addr, SocketAddrV4};

/// Name shared by every rule the monitor's block enforcement creates
/// (`enforce.rs`).
pub const ENFORCE_RULE_NAME: &str = "ds3sm-block";
/// Name shared by every rule the monitor's "leave session" creates
/// (`leave.rs`). Kept apart from [`ENFORCE_RULE_NAME`] so ending a leave
/// never lifts an enforced block.
pub const LEAVE_RULE_NAME: &str = "ds3sm-leave";
/// Name used by the standalone `ds3sm-cli leave` command. A monitor running at
/// the same time clears only [`LEAVE_RULE_NAME`], and the command only this
/// name, so neither removes the other's rules.
pub const LEAVE_CMD_RULE_NAME: &str = "ds3sm-leave-cmd";

/// One address to block: a whole host (every protocol), or one UDP port
/// on it.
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

/// What one rule matches. A host: `protocol=any remoteip=...`, so the
/// direct TCP connection Steam moves a session to when its UDP paths are
/// cut (`tcp.rs`) is blocked with them. An endpoint (a relay's port, shared
/// with other players): `protocol=UDP remoteip=... remoteport=...`.
fn match_args(t: Target) -> Vec<String> {
    match t {
        Target::Host(ip) => vec!["protocol=any".into(), format!("remoteip={ip}")],
        Target::Endpoint(ep) => vec![
            "protocol=UDP".into(),
            format!("remoteip={}", ep.ip()),
            format!("remoteport={}", ep.port()),
        ],
    }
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

/// What a program rule matches besides the program ("leave session",
/// `leave.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgramRule {
    /// All UDP, one direction: every peer-to-peer path, relays included.
    Udp { inbound: bool },
    /// TCP connections made to the program: a player's Steam connecting
    /// straight to this one (the TCP fallback, `tcp.rs`). Steam's own
    /// service connections are all outbound.
    TcpIn,
    /// TCP connections the program makes, except to [`STEAM_SERVICE_PORTS`]:
    /// the TCP fallback towards a player.
    TcpOut,
}

/// Remote TCP ports left open in a leave: the ports Steam's own services
/// use (80 and 443 for the web and the WebSocket connection, 27015-27050
/// for its servers), so Steam stays signed in while its peer-to-peer
/// traffic is cut. A player's Steam listens on other ports.
const STEAM_SERVICE_PORTS: [(u16, u16); 3] = [(80, 80), (443, 443), (27015, 27050)];

/// Every remote port outside [`STEAM_SERVICE_PORTS`], as `netsh` ranges.
fn peer_tcp_ports() -> String {
    let mut out = Vec::new();
    let mut next = 1u32;
    for (lo, hi) in STEAM_SERVICE_PORTS {
        if next < lo as u32 {
            out.push(format!("{next}-{}", lo - 1));
        }
        next = hi as u32 + 1;
    }
    if next <= u16::MAX as u32 {
        out.push(format!("{next}-{}", u16::MAX));
    }
    out.join(",")
}

/// The `netsh` arguments for one rule of a program's cut. No address:
/// whatever path the program uses, now or later, is covered.
fn program_args(name: &str, program: &str, rule: ProgramRule) -> Vec<String> {
    let inbound = matches!(
        rule,
        ProgramRule::Udp { inbound: true } | ProgramRule::TcpIn
    );
    let mut a = vec![
        "advfirewall".into(),
        "firewall".into(),
        "add".into(),
        "rule".into(),
        format!("name={name}"),
        format!("dir={}", if inbound { "in" } else { "out" }),
        "action=block".into(),
        format!("program={program}"),
    ];
    match rule {
        ProgramRule::Udp { .. } => a.push("protocol=UDP".into()),
        ProgramRule::TcpIn => a.push("protocol=TCP".into()),
        ProgramRule::TcpOut => {
            a.push("protocol=TCP".into());
            a.push(format!("remoteport={}", peer_tcp_ports()));
        }
    }
    a
}

/// The rules of a program's cut, in the order they are added: UDP first
/// (the paths a session is on), then TCP (the path Steam would move to).
const PROGRAM_RULES: [ProgramRule; 4] = [
    ProgramRule::Udp { inbound: false },
    ProgramRule::Udp { inbound: true },
    ProgramRule::TcpIn,
    ProgramRule::TcpOut,
];

/// Block the peer-to-peer traffic of `program` (a full path) under `name`:
/// all its UDP in both directions, and its TCP except to Steam's own
/// service ports ([`STEAM_SERVICE_PORTS`]). All or nothing, as
/// [`block_named`]; [`remove_all_named`] lifts it.
///
/// UDP alone is not enough (seen live): with every UDP path
/// cut, Steam moved the session to a direct TCP connection about 10 s
/// later, and the session outlived the leave.
pub fn block_program_p2p(name: &str, program: &str) -> Result<()> {
    for rule in PROGRAM_RULES {
        if let Err(e) = netsh(&program_args(name, program, rule)) {
            remove_all_named(name);
            return Err(e);
        }
    }
    Ok(())
}

/// Run `netsh` by its full path ([`crate::paths::system_tool`]): never a
/// `netsh.exe` that happens to sit beside the (elevated) executable.
pub(crate) fn netsh(args: &[String]) -> Result<String> {
    let out = crate::paths::system_command("netsh.exe")
        .args(args)
        .output()
        .context("running netsh")?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        bail!("netsh {} failed: {}", command_words(args), text.trim());
    }
    Ok(text)
}

/// The command words of a `netsh` call (`advfirewall firewall add rule`)
/// for an error text, without its `key=value` arguments: those hold an
/// address or a program's path, and the text is kept in run files.
fn command_words(args: &[String]) -> String {
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .take_while(|a| !a.contains('='))
        .collect();
    words.join(" ")
}

/// Block `t` in both directions, under `name`. All or nothing: if the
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
/// candidate (Steam tries it first on every reconnect) can't be reached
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
    // netsh exits non-zero when no rule matches, which is fine here.
    netsh(&delete_all_args(name)).is_ok()
}

/// The `netsh` arguments that delete every rule named `name`. Also run
/// directly by a sweep that deletes several names side by side.
pub(crate) fn delete_all_args(name: &str) -> Vec<String> {
    ["advfirewall", "firewall", "delete", "rule"]
        .iter()
        .map(|s| s.to_string())
        .chain([format!("name={name}")])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_text_names_the_command_never_its_arguments() {
        let t = Target::Host("203.0.113.7".parse().unwrap());
        for args in [
            add_args("ds3sm-block", t, false),
            delete_args("ds3sm-block", t),
        ] {
            let words = command_words(&args);
            assert!(words.starts_with("advfirewall firewall "), "{words}");
            assert!(
                !words.contains("203.0.113.7") && !words.contains('='),
                "{words}"
            );
        }
        let program = program_args(
            "ds3sm-leave",
            r"C:\Program Files (x86)\Steam\steam.exe",
            ProgramRule::TcpOut,
        );
        assert_eq!(command_words(&program), "advfirewall firewall add rule");
    }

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
        // A host is cut on every protocol: Steam's TCP fallback goes
        // straight to the player's address.
        assert!(host.contains(&"protocol=any".to_string()));
        let ep = add_args(ENFORCE_RULE_NAME, "192.0.2.7:4380".parse().unwrap(), false);
        assert!(ep.contains(&"dir=out".to_string()));
        assert!(ep.contains(&"remoteport=4380".to_string()));
        assert!(ep.contains(&"protocol=UDP".to_string()));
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
        let h = delete_args(ENFORCE_RULE_NAME, "192.0.2.7".parse().unwrap());
        assert!(h.contains(&"protocol=any".to_string()));
        assert!(h.contains(&"remoteip=192.0.2.7".to_string()));
        assert!(!h.iter().any(|a| a.starts_with("remoteport=")));
    }

    #[test]
    fn a_program_rule_names_the_program_and_no_address() {
        let p = r"C:\Program Files (x86)\Steam\steam.exe";
        let a = program_args(LEAVE_RULE_NAME, p, ProgramRule::Udp { inbound: true });
        assert!(a.contains(&"dir=in".to_string()));
        assert!(a.contains(&"action=block".to_string()));
        assert!(a.contains(&"protocol=UDP".to_string()));
        assert!(a.contains(&format!("program={p}")));
        assert!(a.contains(&"name=ds3sm-leave".to_string()));
        for rule in PROGRAM_RULES {
            let a = program_args(LEAVE_RULE_NAME, p, rule);
            assert!(a.contains(&format!("program={p}")));
            assert!(!a.iter().any(|x| x.starts_with("remoteip=")));
        }
    }

    /// A leave also cuts the TCP path Steam falls back to, and leaves
    /// Steam's own service ports alone.
    #[test]
    fn a_program_cut_covers_tcp_except_steams_own_ports() {
        let p = "steam.exe";
        let dirs: Vec<(bool, bool)> = PROGRAM_RULES
            .iter()
            .map(|r| {
                let a = program_args(LEAVE_RULE_NAME, p, *r);
                (
                    a.contains(&"protocol=TCP".to_string()),
                    a.contains(&"dir=in".to_string()),
                )
            })
            .collect();
        // UDP out, UDP in, TCP in, TCP out.
        assert_eq!(
            dirs,
            [(false, false), (false, true), (true, true), (true, false)]
        );
        let tcp_in = program_args(LEAVE_RULE_NAME, p, ProgramRule::TcpIn);
        assert!(!tcp_in.iter().any(|x| x.starts_with("remoteport=")));
        let tcp_out = program_args(LEAVE_RULE_NAME, p, ProgramRule::TcpOut);
        assert!(
            tcp_out.contains(&"remoteport=1-79,81-442,444-27014,27051-65535".to_string()),
            "{tcp_out:?}"
        );
    }

    /// Every kind of rule has its own name, so clearing one kind (a leave
    /// ending, the standalone command's cleanup) never touches another.
    #[test]
    fn rule_kinds_have_distinct_names() {
        let names = [ENFORCE_RULE_NAME, LEAVE_RULE_NAME, LEAVE_CMD_RULE_NAME];
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    /// A sweep deletes by name only: every rule of that name, any address,
    /// program or direction.
    #[test]
    fn a_sweep_deletes_every_rule_of_one_name() {
        assert_eq!(
            delete_all_args(LEAVE_RULE_NAME),
            [
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                "name=ds3sm-leave"
            ]
        );
    }
}
