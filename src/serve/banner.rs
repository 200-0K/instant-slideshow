//! What `--serve` prints as it starts: the link to open on a phone, as a QR
//! code too when the output is a terminal, and where its files are.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::Path;

use if_addrs::IfAddr;
use qrcode::render::{Renderer, unicode::Dense1x2};
use qrcode::{EcLevel, QrCode};

pub(super) struct Facts<'a> {
    pub host: &'a str,
    pub port: u16,
    pub token: &'a str,
    /// The desktop's state, whose Recent list the page shows.
    pub state: &'a Path,
    /// Where the token is kept; `None` when it came from `--token`.
    pub token_file: Option<&'a Path>,
}

pub(super) fn print(facts: &Facts) {
    let out = Out::detect();
    let found = if facts.host == "0.0.0.0" || facts.host == "::" {
        networks()
    } else {
        let address = if facts.host.contains(':') { format!("[{}]", facts.host) } else { facts.host.to_owned() };
        Found { shown: vec![Network { address, name: String::new() }], left_out: Vec::new() }
    };
    print!("{}", text(facts, &out, &found));
}

/// The networks this computer is on, for a server on all of them.
pub(super) fn networks() -> Found {
    sort(lan_hosts(), default_route())
}

/// The address of the page, with the token that opens it.
pub(super) fn link(address: &str, port: u16, token: &str) -> String {
    format!("http://{address}:{port}/?k={token}")
}

/// How far phones are likely to reach an address, nearest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Reach {
    /// Wi-Fi or Ethernet: phones on the same network.
    Lan,
    /// A network of one's own devices wherever they are (Tailscale, ZeroTier).
    Mesh,
    /// A tunnel to a VPN provider, which phones cannot come in through.
    Tunnel,
    /// A network inside this computer, for virtual machines and containers.
    Virtual,
}

pub(super) struct Network {
    pub address: String,
    pub name: String,
}

/// The addresses to list, likeliest first, and those left out.
pub(super) struct Found {
    pub shown: Vec<Network>,
    /// Their adapters' names.
    left_out: Vec<String>,
}

/// Guesses the reach from the address, whether the link is point-to-point
/// (a tunnel, on Linux and macOS), and the adapter's name, as nothing else
/// tells a VPN or a virtual switch from a Wi-Fi card.  A Hyper-V external
/// switch keeps the real network's address and counts as the network.
fn reach(ip: Ipv4Addr, name: &str, p2p: bool) -> Reach {
    let name = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
    let starts = |words: &[&str]| words.iter().any(|w| name.starts_with(w));
    let [a, b, ..] = ip.octets();
    if has(&["wsl", "default switch", "virtualbox", "vmware", "docker", "podman", "multipass"])
        || starts(&["vboxnet", "vmnet", "virbr", "br-", "lxcbr", "lxdbr", "cni", "flannel"])
        || (name.starts_with("veth") && !name.starts_with("vethernet"))
    {
        Reach::Virtual
    } else if (a == 100 && (64..128).contains(&b)) || has(&["tailscale", "zerotier"]) || starts(&["zt"]) {
        Reach::Mesh
    } else if p2p
        || has(&["vpn", "wireguard", "nordlynx", "mullvad", "proton", "fortinet", "globalprotect", "pangp", "anyconnect"])
        || starts(&["wg", "tun", "tap", "utun", "ppp", "ipsec"])
    {
        Reach::Tunnel
    } else {
        Reach::Lan
    }
}

/// Nearest reach first, then the default route's network, then private
/// addresses.  Lists the networks a phone may come in from (the nearest
/// kind found, and meshes) and leaves out VPN tunnels and virtual adapters.
fn sort(found: Vec<(Ipv4Addr, String, bool)>, default: Option<Ipv4Addr>) -> Found {
    let mut all: Vec<_> = found.into_iter().map(|(ip, name, p2p)| (reach(ip, &name, p2p), ip, name)).collect();
    all.sort_by_key(|&(reach, ip, _)| (reach, Some(ip) != default, !ip.is_private()));
    let limit = all.first().map_or(Reach::Lan, |n| n.0).max(Reach::Mesh);
    let left_out = all.split_off(all.partition_point(|n| n.0 <= limit));
    Found {
        shown: all.into_iter().map(|(_, ip, name)| Network { address: ip.to_string(), name }).collect(),
        left_out: left_out.into_iter().map(|n| n.2).collect(),
    }
}

/// This computer's IPv4 addresses on networks that are up, with the names
/// of their adapters and whether they are point-to-point links.
fn lan_hosts() -> Vec<(Ipv4Addr, String, bool)> {
    let all = if_addrs::get_if_addrs().unwrap_or_default();
    all.into_iter()
        .filter_map(|i| {
            let p2p = i.is_p2p();
            match i.addr {
                IfAddr::V4(ref a) if i.is_oper_up() && !a.ip.is_loopback() && !a.ip.is_link_local() => Some((a.ip, i.name, p2p)),
                _ => None,
            }
        })
        .collect()
}

/// The address of the network the default route uses.  Connecting a UDP
/// socket sends nothing; it only picks the interface.
fn default_route() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

const BOLD: &str = "1";
const GREY: &str = "90";
const LINK: &str = "1;32";
/// Black on white, whatever the terminal's own colours.
const PAPER: &str = "30;107";

/// Where the output goes: a terminal, which shows a QR code that a phone
/// can scan, and whether it takes colours.
struct Out {
    terminal: bool,
    colour: bool,
}

impl Out {
    fn detect() -> Self {
        let terminal = std::io::stdout().is_terminal();
        let colour = terminal && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()) && ansi();
        Out { terminal, colour }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.colour { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
    }
}

/// Turns on colour codes in a Windows console, which shows them as text
/// until asked.
#[cfg(windows)]
fn ansi() -> bool {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE, SetConsoleMode,
    };
    // SAFETY: plain calls on this process's own console.
    unsafe {
        let Ok(out) = GetStdHandle(STD_OUTPUT_HANDLE) else { return false };
        let mut mode = CONSOLE_MODE::default();
        GetConsoleMode(out, &mut mode).is_ok() && SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
    }
}

#[cfg(not(windows))]
fn ansi() -> bool {
    std::env::var_os("TERM").is_none_or(|t| t != "dumb")
}

fn text(f: &Facts, out: &Out, found: &Found) -> String {
    let link = |address: &str| link(address, f.port, f.token);
    let mut s = String::new();
    if out.colour {
        // The console window's title.
        s.push_str("\x1b]0;Instant Slideshow - web view\x07");
    }
    let _ = write!(s, "\n  {} {}\n\n", out.paint(BOLD, "Instant Slideshow"), out.paint(GREY, "· web view"));
    match found.shown.first() {
        None => {
            let _ = writeln!(s, "  Open {} on a phone on the same network.", link("<this-computer's-address>"));
        }
        Some(best) => {
            let code = if out.terminal { qr(&link(&best.address), out.colour) } else { None };
            if let Some(rows) = code {
                let more = if found.shown.len() > 1 { "a link" } else { "the link" };
                let _ = writeln!(s, "  On a phone on the same network, scan this with the camera or open {more} below.\n");
                for row in rows {
                    let _ = writeln!(s, "  {}", out.paint(PAPER, &row));
                }
                s.push('\n');
            } else {
                let _ = writeln!(s, "  Open on a phone on the same network:");
            }
            let width = found.shown.iter().map(|n| link(&n.address).len()).max().unwrap_or(0);
            for (i, n) in found.shown.iter().enumerate() {
                let mut line = format!("{:width$}", link(&n.address));
                if i == 0 {
                    line = out.paint(LINK, &line);
                }
                if !n.name.is_empty() {
                    line = format!("{line}   {}", out.paint(GREY, &n.name));
                }
                let _ = writeln!(s, "  {}", line.trim_end());
            }
        }
    }
    if !found.left_out.is_empty() {
        let names = found.left_out.join(", ");
        let _ = writeln!(s, "  {}", out.paint(GREY, &format!("Left out (VPN and virtual adapters): {names}")));
    }
    let key = f.token_file.map_or_else(|| "set by --token".to_owned(), |p| p.display().to_string());
    let _ = write!(
        s,
        "\n  {}  {}\n  {}  {key}\n  {}\n\n",
        out.paint(GREY, "Recent list"),
        f.state.display(),
        out.paint(GREY, "Access key "),
        out.paint(GREY, "Press Ctrl+C to stop."),
    );
    s
}

/// Scanners need this much light margin, in modules, round the code.
const QUIET: usize = 2;
/// Wider codes (longer links) may not fit the window; the link is still
/// printed.
const MAX_QR: usize = 57;

/// The link as a QR code in text, two rows of modules to a line.  With
/// colours, block characters draw the dark modules on a white background.
/// Without, they draw the light ones, as text is light on a dark terminal.
fn qr(link: &str, colour: bool) -> Option<Vec<String>> {
    let code = QrCode::with_error_correction_level(link, EcLevel::L).ok()?;
    let width = code.width();
    if width > MAX_QR {
        return None;
    }
    // The renderer draws its "dark" pixels with blocks.
    let (dark, light) = if colour { (Dense1x2::Dark, Dense1x2::Light) } else { (Dense1x2::Light, Dense1x2::Dark) };
    let text = Renderer::<Dense1x2>::new(&code.to_colors(), width, QUIET as u32).dark_color(dark).light_color(light).build();
    Some(text.lines().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(hosts: &[(&str, &str)], default: &str) -> Found {
        // Linux's and macOS's tunnels (a "tun" or "wg" in the tests) say
        // they are point-to-point.
        let p2p = |name: &str| ["tailscale0", "wg0", "tun0"].contains(&name);
        let hosts = hosts.iter().map(|(ip, name)| (ip.parse().unwrap(), (*name).to_owned(), p2p(name))).collect();
        sort(hosts, default.parse().ok())
    }

    fn names(networks: &[Network]) -> Vec<&str> {
        networks.iter().map(|n| n.name.as_str()).collect()
    }

    #[test]
    fn the_home_network_first_even_behind_a_vpn() {
        // A Windows computer with a VPN holding the default route.
        let windows = found(
            &[
                ("10.185.7.57", "wgpia0"),
                ("192.168.1.208", "Ethernet"),
                ("172.18.128.1", "vEthernet (Default Switch)"),
                ("172.29.160.1", "vEthernet (WSL (Hyper-V firewall))"),
                ("100.98.216.62", "Tailscale"),
            ],
            "10.185.7.57",
        );
        assert_eq!(names(&windows.shown), ["Ethernet", "Tailscale"]);
        assert_eq!(windows.left_out, ["wgpia0", "vEthernet (Default Switch)", "vEthernet (WSL (Hyper-V firewall))"]);

        let linux = found(
            &[
                ("172.17.0.1", "docker0"),
                ("192.168.122.1", "virbr0"),
                ("100.64.1.2", "tailscale0"),
                ("10.0.0.5", "eth0"),
                ("10.8.0.6", "tun0"),
                ("192.168.1.20", "wlan0"),
            ],
            "192.168.1.20",
        );
        assert_eq!(names(&linux.shown), ["wlan0", "eth0", "tailscale0"]);
        assert_eq!(linux.left_out, ["tun0", "docker0", "virbr0"]);

        // A Hyper-V external switch is the real network.
        let bridged = found(&[("192.168.1.50", "vEthernet (External)"), ("8.8.4.4", "public")], "");
        assert_eq!(names(&bridged.shown), ["vEthernet (External)", "public"]);
    }

    #[test]
    fn with_only_a_vpn_or_virtual_adapters_lists_the_nearest() {
        let vpn = found(&[("172.29.160.1", "vEthernet (WSL)"), ("10.8.0.2", "wg0")], "");
        assert_eq!(names(&vpn.shown), ["wg0"]);
        assert_eq!(vpn.left_out, ["vEthernet (WSL)"]);
        let virtual_only = found(&[("172.17.0.1", "docker0")], "");
        assert_eq!(names(&virtual_only.shown), ["docker0"]);
        assert!(found(&[], "").shown.is_empty());
    }

    #[test]
    fn a_qr_code_with_its_margin() {
        let link = "http://192.168.1.208:8765/?k=AbCdEfGhIjKlMnOpQrStUv";
        let width = QrCode::with_error_correction_level(link, EcLevel::L).unwrap().width();
        for colour in [true, false] {
            let rows = qr(link, colour).unwrap();
            let size = width + 2 * QUIET;
            assert_eq!(rows.len(), size.div_ceil(2));
            assert!(rows.iter().all(|r| r.chars().count() == size));
            // The margin is light: blank with colours, solid without.
            let margin = if colour { ' ' } else { '█' };
            assert!(rows[0].chars().all(|c| c == margin));
            let (last, rows) = rows.split_last().unwrap();
            assert!(rows.iter().all(|r| r.starts_with(margin) && r.ends_with(margin)));
            // The last line's lower half is past the code.
            assert!(last.chars().all(|c| c == if colour { ' ' } else { '▀' }));
        }
        assert!(qr(&"x".repeat(400), true).is_none());
    }

    #[test]
    fn plain_text_when_not_a_terminal() {
        let facts = Facts { host: "0.0.0.0", port: 8765, token: "tok", state: Path::new("/s/state.json"), token_file: None };
        let out = Out { terminal: false, colour: false };
        let text = text(&facts, &out, &found(&[("192.168.1.2", "wlan0"), ("172.17.0.1", "docker0")], ""));
        assert!(!text.contains('\x1b') && !text.contains('█'));
        assert!(text.contains("  http://192.168.1.2:8765/?k=tok   wlan0\n"));
        assert!(text.contains("Left out (VPN and virtual adapters): docker0"));
        assert!(text.contains("set by --token"));
        let none = super::text(&facts, &out, &found(&[], ""));
        assert!(none.contains("Open http://<this-computer's-address>:8765/?k=tok on a phone"));
    }
}
