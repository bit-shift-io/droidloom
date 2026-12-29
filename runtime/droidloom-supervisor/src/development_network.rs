//! Bounded network plumbing for the executable development cell.
//!
//! Linux remains the network implementation. This module only creates a veth
//! pair, assigns the host gateway, answers DHCP on it, and installs narrowly
//! named nftables rules for outbound forwarding/NAT. Android sees its end as
//! `wlan0`, the link Droidloom's wificond and supplicant report as one Wi-Fi
//! access point, and runs its normal networking services on it inside the
//! private namespace. Each side is one `ip -batch` and the rules are one `nft`
//! transaction, so a cell start spawns three helpers.

use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::development::DevelopmentError;
use crate::{CellSpec, LanPortSet, LanProtocol};
use crate::dhcp_responder::{DhcpResponder, Lease};
use crate::discovery_relay::{self, DiscoveryRelay};

const HOST_IPV4_CIDR: &str = "10.177.0.1/30";
const CELL_IPV4_CIDR: &str = "10.177.0.2/32";
const CELL_INTERFACE: &str = "wlan0";
// Locally administered, so it never names real hardware. Android keeps one
// address for its Wi-Fi interface across cell starts.
const CELL_MAC: &str = "02:64:6c:00:00:02";
// The lease DHCP gives the cell: the address above, the host as its gateway.
const LEASE: Lease = Lease {
    server: Ipv4Addr::new(10, 177, 0, 1),
    client: Ipv4Addr::new(10, 177, 0, 2),
    prefix_len: 30,
};
/// Android's private ADB port, never forwarded from the LAN.
const ADB_PORT: u16 = 5555;
const IPV4_FORWARD_PATH: &str = "/proc/sys/net/ipv4/ip_forward";
const IPV4_FORWARD_STATE_FILE: &str = "host-ipv4-forward.before";
const NETNS_DIR: &str = "/run/netns";
const NET_CLASS_DIR: &str = "/sys/class/net";

#[derive(Clone, Debug, Eq, PartialEq)]
struct NetworkNames {
    namespace: String,
    host_interface: String,
    filter_table: String,
    nat_table: String,
}

impl NetworkNames {
    fn for_spec(spec: &CellSpec) -> Self {
        let uid = spec.host_uid;
        Self {
            namespace: format!("droidloom-u{uid}"),
            host_interface: format!("dlh{uid}"),
            filter_table: format!("droidloom_u{uid}"),
            nat_table: format!("droidloom_u{uid}_nat"),
        }
    }
}

/// Live host-owned networking objects for one development cell.
pub(crate) struct DevelopmentNetwork {
    names: NetworkNames,
    runtime_dir: PathBuf,
    lan_ports: LanPortSet,
    lan_discovery: bool,
    resources: Vec<NetworkResource>,
    previous_ipv4_forward: Option<String>,
    dhcp: Option<DhcpResponder>,
    discovery: Option<DiscoveryRelay>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NetworkResource {
    Namespace,
    HostInterface,
    FilterTable,
    NatTable,
    UfwForwardRule,
    UfwLanRule,
}

impl DevelopmentNetwork {
    /// Create the private namespace and its single outbound kernel path.
    pub(crate) fn create(spec: &CellSpec) -> Result<Self, DevelopmentError> {
        let mut network = Self {
            names: NetworkNames::for_spec(spec),
            runtime_dir: spec.runtime_dir.clone(),
            lan_ports: spec.lan_ports.clone(),
            lan_discovery: spec.lan_discovery,
            resources: Vec::new(),
            previous_ipv4_forward: None,
            dhcp: None,
            discovery: None,
        };

        if let Err(error) = network.setup() {
            if let Err(cleanup_error) = network.teardown() {
                eprintln!(
                    "droidloom-supervisor: network setup failed: {error}; cleanup also failed: {cleanup_error}"
                );
            }
            return Err(error);
        }
        Ok(network)
    }

    pub(crate) fn namespace(&self) -> &str {
        &self.names.namespace
    }

    fn setup(&mut self) -> Result<(), DevelopmentError> {
        self.setup_links()?;
        self.dhcp = Some(
            DhcpResponder::start(&self.names.host_interface, LEASE)
                .map_err(|source| io_error("answer DHCP on the cell link", source))?,
        );
        self.enable_forwarding()?;
        self.setup_rules()?;
        self.setup_ufw_forwarding()?;
        if self.lan_discovery {
            self.discovery = Some(
                DiscoveryRelay::start(&self.names.host_interface, LEASE.client)
                    .map_err(|source| io_error("relay LAN discovery for the cell", source))?,
            );
        }
        Ok(())
    }

    fn setup_ufw_forwarding(&mut self) -> Result<(), DevelopmentError> {
        // A separate nftables accept verdict cannot override UFW's later drop.
        // Add only our exact outbound source/interface rule to its user chain.
        // It is transient and never modifies UFW's persistent configuration.
        if ufw_chain_exists()? {
            run("iptables", ufw_rule_arguments("-I", &self.names))?;
            self.resources.push(NetworkResource::UfwForwardRule);
            if !self.lan_ports.is_empty() {
                run("iptables", ufw_lan_rule_arguments("-I", &self.names))?;
                self.resources.push(NetworkResource::UfwLanRule);
            }
        }
        Ok(())
    }

    fn setup_links(&mut self) -> Result<(), DevelopmentError> {
        let NetworkNames {
            namespace,
            host_interface,
            ..
        } = &self.names;
        // The peer is created inside the namespace as wlan0, so it never
        // appears on the host under a temporary name.
        let host = run_script(
            "ip",
            ["-batch", "-"],
            &format!(
                "netns add {namespace}\n\
                 link add {host_interface} type veth peer name {CELL_INTERFACE} netns {namespace}\n\
                 address add {HOST_IPV4_CIDR} dev {host_interface}\n\
                 link set {host_interface} up\n"
            ),
        );
        // A batch stops at its first failing line; own whatever it created.
        if namespace_exists(namespace) {
            self.resources.push(NetworkResource::Namespace);
        }
        if link_exists(host_interface) {
            self.resources.push(NetworkResource::HostInterface);
        }
        host?;
        run_script(
            "ip",
            ["-n", namespace, "-batch", "-"],
            &format!(
                "link set lo up\n\
                 link set {CELL_INTERFACE} address {CELL_MAC}\n\
                 link set {CELL_INTERFACE} up\n"
            ),
        )
    }

    fn enable_forwarding(&mut self) -> Result<(), DevelopmentError> {
        let forwarding = fs::read_to_string(IPV4_FORWARD_PATH)
            .map_err(|source| io_error("read host IPv4 forwarding state", source))?;
        fs::write(self.forwarding_state_path(), forwarding.as_bytes())
            .map_err(|source| io_error("record host IPv4 forwarding state", source))?;
        self.previous_ipv4_forward = Some(forwarding.clone());
        if forwarding.trim() != "1" {
            fs::write(IPV4_FORWARD_PATH, "1\n")
                .map_err(|source| io_error("enable host IPv4 forwarding", source))?;
        }
        Ok(())
    }

    /// Install both tables in one nftables transaction: all of it or nothing.
    fn setup_rules(&mut self) -> Result<(), DevelopmentError> {
        run_script(
            "nft",
            ["-f", "-"],
            &rules(&self.names, &self.lan_ports, self.lan_discovery),
        )?;
        self.resources.push(NetworkResource::FilterTable);
        self.resources.push(NetworkResource::NatTable);
        Ok(())
    }

    /// Remove every object created by this instance in reverse ownership order.
    pub(crate) fn teardown(&mut self) -> Result<(), DevelopmentError> {
        let mut first_error = None;
        // Stop answering before the link goes away.
        self.dhcp = None;
        self.discovery = None;

        while let Some(resource) = self.resources.pop() {
            let result = match resource {
                NetworkResource::UfwForwardRule => remove_ufw_rule(&self.names),
                NetworkResource::UfwLanRule => remove_ufw_lan_rule(&self.names),
                NetworkResource::Namespace => run("ip", ["netns", "delete", &self.names.namespace]),
                NetworkResource::HostInterface => {
                    run("ip", ["link", "delete", &self.names.host_interface])
                }
                NetworkResource::FilterTable => {
                    run("nft", ["delete", "table", "inet", &self.names.filter_table])
                }
                NetworkResource::NatTable => {
                    run("nft", ["delete", "table", "ip", &self.names.nat_table])
                }
            };
            record_error(&mut first_error, result);
        }
        if let Some(previous) = self.previous_ipv4_forward.take() {
            if previous.trim() != "1" {
                record_error(
                    &mut first_error,
                    fs::write(IPV4_FORWARD_PATH, previous)
                        .map_err(|source| io_error("restore host IPv4 forwarding", source)),
                );
            }
            record_error(
                &mut first_error,
                remove_file_if_present(
                    &self.forwarding_state_path(),
                    "remove host IPv4 forwarding state",
                ),
            );
        }

        first_error.map_or(Ok(()), Err)
    }

    /// Remove exact, deterministically named objects left by an interrupted
    /// daemon. This never enumerates or deletes unrelated host networking.
    pub(crate) fn recover(spec: &CellSpec) -> Result<(), DevelopmentError> {
        let names = NetworkNames::for_spec(spec);
        let mut first_error = None;

        record_error(&mut first_error, remove_ufw_rule(&names));
        record_error(&mut first_error, remove_ufw_lan_rule(&names));
        record_error(
            &mut first_error,
            run_script(
                "nft",
                ["-f", "-"],
                &format!(
                    "destroy table ip {}\ndestroy table inet {}\n",
                    names.nat_table, names.filter_table
                ),
            ),
        );
        if link_exists(&names.host_interface) {
            record_error(
                &mut first_error,
                run("ip", ["link", "delete", &names.host_interface]),
            );
        }
        if namespace_exists(&names.namespace) {
            record_error(
                &mut first_error,
                run("ip", ["netns", "delete", &names.namespace]),
            );
        }

        let forwarding_state = spec.runtime_dir.join(IPV4_FORWARD_STATE_FILE);
        match fs::read_to_string(&forwarding_state) {
            Ok(previous) => {
                record_error(
                    &mut first_error,
                    fs::write(IPV4_FORWARD_PATH, previous).map_err(|source| {
                        io_error("restore stale host IPv4 forwarding state", source)
                    }),
                );
                record_error(
                    &mut first_error,
                    remove_file_if_present(
                        &forwarding_state,
                        "remove stale host IPv4 forwarding state",
                    ),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                record_error(
                    &mut first_error,
                    Err(io_error("read stale host IPv4 forwarding state", source)),
                );
            }
        }

        first_error.map_or(Ok(()), Err)
    }

    fn forwarding_state_path(&self) -> PathBuf {
        // `runtime_dir` has already been created mode 0700 before networking
        // starts, so this recovery record is not exposed to the Android cell.
        self.runtime_dir.join(IPV4_FORWARD_STATE_FILE)
    }
}

/// The cell's nftables tables. Android starts every connection itself unless
/// `lan_ports` names host ports to forward to it: TCP addressed to the host,
/// and UDP addressed to the host or broadcast or multicast, which LAN app
/// discovery (KDE Connect, `LocalSend`) uses. The kernel forwards only packets
/// addressed to this host, so those UDP datagrams are marked as such first.
///
/// With `lan_discovery`, Android's mDNS and SSDP multicast also reaches the
/// host, for the discovery relay to copy to the LAN.
fn rules(names: &NetworkNames, lan_ports: &LanPortSet, lan_discovery: bool) -> String {
    let NetworkNames {
        host_interface: host,
        filter_table,
        nat_table,
        ..
    } = names;
    let cell = LEASE.client;
    let mut input_discovery = String::new();
    if lan_discovery {
        let groups: Vec<String> = discovery_relay::GROUPS.iter().map(|g| g.ip().to_string()).collect();
        let ports: Vec<String> = discovery_relay::GROUPS.iter().map(|g| g.port().to_string()).collect();
        input_discovery = format!(
            "\t\tiifname \"{host}\" ip saddr {CELL_IPV4_CIDR} ip daddr {{ {} }} udp dport {{ {} }} accept\n",
            groups.join(", "),
            ports.join(", ")
        );
    }
    let mut forward_lan = String::new();
    let mut prerouting = String::new();
    if !lan_ports.is_empty() {
        forward_lan =
            format!("\t\toifname \"{host}\" ip daddr {CELL_IPV4_CIDR} ct status dnat accept\n");
        let mut forward = String::new();
        match lan_ports {
            // Each new connection or datagram goes to Android unless a host
            // program has a socket for it then, so the host keeps its own
            // services (SSH, mDNS, DHCP) as they come and go.
            LanPortSet::Every(_) => {
                let _ = write!(
                    forward,
                    "\t\tiifname {{ \"{host}\", \"lo\" }} return\n\
                     \t\tmeta l4proto {{ tcp, udp }} th dport {ADB_PORT} return\n\
                     \t\tsocket transparent 0 return\n\
                     \t\tfib daddr type local meta l4proto tcp dnat to {cell}\n\
                     \t\tfib daddr type {{ local, broadcast, multicast }} meta l4proto udp meta pkttype set host dnat to {cell}\n"
                );
            }
            LanPortSet::Listed(lan_ports) => {
                for protocol in [LanProtocol::Tcp, LanProtocol::Udp] {
                    let ports: Vec<String> = lan_ports
                        .iter()
                        .filter(|range| range.protocol == protocol)
                        .map(|range| match range.last {
                            Some(last) if last != range.first => format!("{}-{last}", range.first),
                            _ => range.first.to_string(),
                        })
                        .collect();
                    if ports.is_empty() {
                        continue;
                    }
                    let (types, mark) = match protocol {
                        LanProtocol::Tcp => ("local", ""),
                        LanProtocol::Udp => ("{ local, broadcast, multicast }", " meta pkttype set host"),
                    };
                    let _ = writeln!(
                        forward,
                        "\t\tiifname != {{ \"{host}\", \"lo\" }} fib daddr type {types} {name} dport {{ {list} }}{mark} dnat to {cell}",
                        name = protocol.name(),
                        list = ports.join(", "),
                    );
                }
            }
        }
        prerouting = format!(
            "\tchain prerouting {{\n\t\ttype nat hook prerouting priority dstnat; policy accept;\n{forward}\t}}\n"
        );
    }
    format!(
        r#"table inet {filter_table} {{
	chain input {{
		type filter hook input priority filter; policy accept;
		iifname "{host}" ip saddr {CELL_IPV4_CIDR} tcp sport 5555 ct state established accept
{input_discovery}		iifname "{host}" drop
	}}
	chain forward {{
		type filter hook forward priority filter; policy accept;
		iifname "{host}" ip saddr != {CELL_IPV4_CIDR} drop
		iifname "{host}" ip saddr {CELL_IPV4_CIDR} accept
		oifname "{host}" ip daddr {CELL_IPV4_CIDR} ct state established,related accept
{forward_lan}		oifname "{host}" drop
	}}
}}
table ip {nat_table} {{
{prerouting}	chain postrouting {{
		type nat hook postrouting priority srcnat; policy accept;
		ip saddr {CELL_IPV4_CIDR} masquerade
	}}
}}
"#
    )
}

/// UFW's forward policy drops what `lan_ports` forwards in; this accepts
/// exactly that: connections to the cell that nftables redirected.
fn ufw_lan_rule_arguments<'a>(operation: &'a str, names: &'a NetworkNames) -> [&'a str; 17] {
    [
        "-w",
        operation,
        "ufw-user-forward",
        "-o",
        &names.host_interface,
        "-d",
        CELL_IPV4_CIDR,
        "-m",
        "conntrack",
        "--ctstate",
        "DNAT",
        "-m",
        "comment",
        "--comment",
        &names.namespace,
        "-j",
        "ACCEPT",
    ]
}

fn ufw_rule_arguments<'a>(operation: &'a str, names: &'a NetworkNames) -> [&'a str; 13] {
    [
        "-w",
        operation,
        "ufw-user-forward",
        "-i",
        &names.host_interface,
        "-s",
        CELL_IPV4_CIDR,
        "-m",
        "comment",
        "--comment",
        &names.namespace,
        "-j",
        "ACCEPT",
    ]
}

fn ufw_chain_exists() -> Result<bool, DevelopmentError> {
    match droidloom_cpu_placement::command("iptables")
        .args(["-w", "-S", "ufw-user-forward"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => Ok(status.success()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("inspect UFW forwarding chain", error)),
    }
}

fn remove_ufw_lan_rule(names: &NetworkNames) -> Result<(), DevelopmentError> {
    if ufw_chain_exists()? && command_succeeds("iptables", ufw_lan_rule_arguments("-C", names))? {
        run("iptables", ufw_lan_rule_arguments("-D", names))?;
    }
    Ok(())
}

fn remove_ufw_rule(names: &NetworkNames) -> Result<(), DevelopmentError> {
    if ufw_chain_exists()? && command_succeeds("iptables", ufw_rule_arguments("-C", names))? {
        run("iptables", ufw_rule_arguments("-D", names))?;
    }
    Ok(())
}

fn command_succeeds<const N: usize>(
    program: &str,
    args: [&str; N],
) -> Result<bool, DevelopmentError> {
    droidloom_cpu_placement::command(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .map_err(|source| io_error(&format!("execute {program}"), source))
}

fn namespace_exists(namespace: &str) -> bool {
    Path::new(NETNS_DIR).join(namespace).exists()
}

fn link_exists(interface: &str) -> bool {
    Path::new(NET_CLASS_DIR).join(interface).exists()
}

fn remove_file_if_present(path: &Path, context: &str) -> Result<(), DevelopmentError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_error(context, source)),
    }
}

fn run<const N: usize>(program: &str, args: [&str; N]) -> Result<(), DevelopmentError> {
    let status = droidloom_cpu_placement::command(program)
        .args(args)
        .status()
        .map_err(|source| io_error(&format!("execute {program}"), source))?;
    command_status(program, status)
}

/// Run `program` once with `script` on its standard input.
fn run_script<const N: usize>(
    program: &str,
    args: [&str; N],
    script: &str,
) -> Result<(), DevelopmentError> {
    let mut child = droidloom_cpu_placement::command(program)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|source| io_error(&format!("execute {program}"), source))?;
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(script.as_bytes()));
    let status = child
        .wait()
        .map_err(|source| io_error(&format!("wait for {program}"), source))?;
    written.map_err(|source| io_error(&format!("write {program} script"), source))?;
    command_status(program, status)
}

fn command_status(program: &str, status: std::process::ExitStatus) -> Result<(), DevelopmentError> {
    if status.success() {
        Ok(())
    } else {
        Err(DevelopmentError::Command {
            program: program.into(),
            status,
        })
    }
}

fn record_error(slot: &mut Option<DevelopmentError>, result: Result<(), DevelopmentError>) {
    if let Err(error) = result
        && slot.is_none()
    {
        *slot = Some(error);
    }
}

fn io_error(context: &str, source: std::io::Error) -> DevelopmentError {
    DevelopmentError::Io {
        context: context.into(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdRange, LanPorts};
    use std::path::PathBuf;

    fn spec(host_uid: u32) -> CellSpec {
        CellSpec {
            host_uid,
            subordinate_uids: IdRange {
                start: 100_000,
                count: 100_000,
            },
            subordinate_gids: IdRange {
                start: 200_000,
                count: 100_000,
            },
            image_dir: PathBuf::from("/images"),
            gapps_dir: None,
            vendor_image: PathBuf::from("/images/vendor.img"),
            android_init: None,
            android_file_overrides: Vec::new(),
            android_runtime_directories: Vec::new(),
            shared_storage_directories: Vec::new(),
            share_user_folders: false,
            data_dir: PathBuf::from("/data"),
            runtime_dir: PathBuf::from("/run/droidloom/cells/test"),
            gpu: Default::default(),
            render_node: PathBuf::from("/dev/dri/renderD128"),
            graphics_backend: crate::GraphicsBackend::default(),
            denial_socket: PathBuf::from("/run/user/1001/denial.sock"),
            lan_ports: crate::LanPortSet::default(),
            lan_discovery: false,
        }
    }

    #[test]
    fn network_objects_are_stable_and_interface_names_fit_linux() {
        let names = NetworkNames::for_spec(&spec(1001));
        assert_eq!(names.namespace, "droidloom-u1001");
        assert_eq!(names.host_interface, "dlh1001");
        assert!(names.host_interface.len() < libc::IF_NAMESIZE);
    }

    #[test]
    fn without_lan_ports_nothing_reaches_android_unasked() {
        let rules = rules(&NetworkNames::for_spec(&spec(1000)), &LanPortSet::default(), false);
        assert!(!rules.contains("dnat"));
        assert!(!rules.contains("prerouting"));
        assert!(rules.contains("oifname \"dlh1000\" drop"));
    }

    #[test]
    fn lan_ports_forward_to_android_and_mark_udp_discovery_for_this_host() {
        let ports = [
            LanPorts {
                protocol: LanProtocol::Tcp,
                first: 1714,
                last: Some(1764),
            },
            LanPorts {
                protocol: LanProtocol::Udp,
                first: 1714,
                last: Some(1764),
            },
            LanPorts {
                protocol: LanProtocol::Udp,
                first: 53317,
                last: None,
            },
        ];
        let rules = rules(&NetworkNames::for_spec(&spec(1000)), &LanPortSet::Listed(ports.to_vec()), false);
        assert!(rules.contains(
            "iifname != { \"dlh1000\", \"lo\" } fib daddr type local tcp dport { 1714-1764 } dnat to 10.177.0.2\n"
        ));
        assert!(rules.contains(
            "iifname != { \"dlh1000\", \"lo\" } fib daddr type { local, broadcast, multicast } udp dport { 1714-1764, 53317 } meta pkttype set host dnat to 10.177.0.2\n"
        ));
        // Only what was redirected passes, before the link's final drop.
        let accept = rules
            .find("oifname \"dlh1000\" ip daddr 10.177.0.2/32 ct status dnat accept")
            .unwrap();
        assert!(accept < rules.find("oifname \"dlh1000\" drop").unwrap());
    }

    #[test]
    fn every_port_goes_to_android_unless_the_host_has_a_socket_for_it() {
        let rules = rules(
            &NetworkNames::for_spec(&spec(1000)),
            &LanPortSet::Every("*".into()),
            false,
        );
        let at = |text: &str| rules.find(text).unwrap_or_else(|| panic!("{text}"));
        let dnat = at("fib daddr type local meta l4proto tcp dnat to 10.177.0.2");
        // The cell link, ADB and every port a host program uses stay out.
        assert!(at("iifname { \"dlh1000\", \"lo\" } return") < dnat);
        assert!(at("meta l4proto { tcp, udp } th dport 5555 return") < dnat);
        assert!(at("socket transparent 0 return") < dnat);
        assert!(rules.contains("meta l4proto udp meta pkttype set host dnat to 10.177.0.2"));
        assert!(rules.contains("ct status dnat accept"));
    }

    #[test]
    fn lan_discovery_lets_only_android_multicast_discovery_reach_the_host() {
        let names = NetworkNames::for_spec(&spec(1000));
        assert!(!rules(&names, &LanPortSet::default(), false).contains("5353"));
        let rules = rules(&names, &LanPortSet::default(), true);
        let accept = rules
            .find("iifname \"dlh1000\" ip saddr 10.177.0.2/32 ip daddr { 224.0.0.251, 239.255.255.250 } udp dport { 5353, 1900 } accept")
            .unwrap();
        assert!(accept < rules.find("iifname \"dlh1000\" drop").unwrap());
    }

    #[test]
    fn cell_and_gateway_use_the_same_bounded_subnet() {
        assert_eq!(HOST_IPV4_CIDR, "10.177.0.1/30");
        assert_eq!(CELL_IPV4_CIDR, "10.177.0.2/32");
        // DHCP hands out exactly the address the firewall rules name.
        assert_eq!(
            format!("{}/{}", LEASE.server, LEASE.prefix_len),
            HOST_IPV4_CIDR
        );
        assert_eq!(format!("{}/32", LEASE.client), CELL_IPV4_CIDR);
    }
}
