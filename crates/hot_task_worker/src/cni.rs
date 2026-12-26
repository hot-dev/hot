use crate::guest_network::{SUBNET, guest_policy};
use std::collections::HashSet;

/// CNI (Container Network Interface) helpers for Kata container networking.
///
/// Manages network namespace lifecycle and invokes the CNI bridge plugin to
/// provide outbound internet access from Kata microVMs. The flow is:
///   1. `setup(container_id)` — create a netns + call CNI ADD (bridge + IPAM)
///   2. Pass the netns path in the OCI spec so Kata's tcfilter model wires it
///      into the VM (tc redirects between the veth and the VM's tap)
///   3. `teardown(container_id, stopped)` — call CNI DEL + remove the netns
///
/// All operations run via `nsenter -t 1 -m -n` so they execute in the HOST's
/// mount and network namespaces. This is required when the task worker itself
/// runs inside an ECS container — netns bind-mounts and bridge/iptables rules
/// must be visible to the host where Kata's containerd shim operates.
const CNI_BIN_DIR: &str = "/opt/cni/bin";
const NETNS_DIR: &str = "/var/run/netns";
const IP_BIN: &str = "/usr/sbin/ip";
const IPTABLES_BIN: &str = "/usr/sbin/iptables";
const IP6TABLES_BIN: &str = "/usr/sbin/ip6tables";
const BRIDGE_NAME: &str = "kata-br0";
const TASK_CHAIN_PREFIX: &str = "HKT-";

/// Path on the HOST where we write a resolv.conf for Kata VMs to use.
/// The guest rootfs may contain stale DNS (e.g. Azure DNS from a CI build),
/// so we generate a correct one from the host's actual DNS config.
pub const RESOLV_CONF_HOST_PATH: &str = "/var/lib/kata/resolv.conf";

/// Prefix for commands that must run in the host's mount + network namespaces.
/// With `pidMode: "host"` on the ECS task, PID 1 is the host init process.
const NSENTER: &[&str] = &["nsenter", "-t", "1", "-m", "-n", "--"];

fn bridge_config() -> &'static str {
    // ipMasq is false — we manage iptables rules ourselves in ensure_iptables()
    // because the bridge plugin's ipMasq silently fails when run through nsenter
    // (nf_tables backend / PATH incompatibility).
    r#"{
  "cniVersion": "1.0.0",
  "name": "kata-bridge",
  "type": "bridge",
  "bridge": "kata-br0",
  "isGateway": true,
  "ipMasq": false,
  "macspoofchk": true,
  "portIsolation": true,
  "ipam": {
    "type": "host-local",
    "subnet": "10.88.0.0/16",
    "routes": [{ "dst": "0.0.0.0/0" }]
  }
}"#
}

pub fn netns_path(container_id: &str) -> String {
    format!("{}/{}", NETNS_DIR, container_id)
}

/// Build a Command that runs via nsenter in the host's mount+network namespace.
pub(crate) fn host_command(program: &str, args: &[&str]) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(NSENTER[0]);
    cmd.kill_on_drop(true);
    cmd.args(&NSENTER[1..]);
    cmd.arg(program);
    cmd.args(args);
    cmd
}

/// Ensure iptables rules exist for kata-br0 MASQUERADE and FORWARD.
/// Idempotent — checks before adding. Called once on startup and is a
/// prerequisite for any container to have outbound internet access.
pub async fn ensure_iptables() -> Result<(), String> {
    // The per-task chains below only see same-bridge (guest-to-guest) traffic
    // when the kernel passes bridged frames through iptables. Docker usually
    // enables this as a side effect; enforce it so isolation never depends on
    // that.
    ensure_bridge_netfilter().await?;
    ensure_ipv6_blocked().await?;

    // Remove the legacy bridge-wide allows. They bypass per-task policy and
    // one of them explicitly allowed guest-to-guest traffic.
    for rule in [
        vec![
            "-D",
            "FORWARD",
            "-i",
            BRIDGE_NAME,
            "!",
            "-o",
            BRIDGE_NAME,
            "-j",
            "ACCEPT",
        ],
        vec![
            "-D",
            "FORWARD",
            "-i",
            BRIDGE_NAME,
            "-o",
            BRIDGE_NAME,
            "-j",
            "ACCEPT",
        ],
    ] {
        while iptables_rule_exists(
            &std::iter::once("-C")
                .chain(std::iter::once("FORWARD"))
                .chain(rule.iter().skip(2).copied())
                .collect::<Vec<_>>(),
        )
        .await
        {
            run_iptables(&rule).await?;
        }
    }

    // NAT: MASQUERADE traffic from the CNI subnet to the outside world.
    if !iptables_rule_exists(&[
        "-t",
        "nat",
        "-C",
        "POSTROUTING",
        "-s",
        SUBNET,
        "!",
        "-d",
        SUBNET,
        "-j",
        "MASQUERADE",
    ])
    .await
    {
        run_iptables(&[
            "-t",
            "nat",
            "-A",
            "POSTROUTING",
            "-s",
            SUBNET,
            "!",
            "-d",
            SUBNET,
            "-j",
            "MASQUERADE",
        ])
        .await?;
        tracing::debug!("cni.iptables: added MASQUERADE rule for {SUBNET}");
    }

    // FORWARD: only allow replies here. Each task gets a source-specific
    // public-egress chain in setup(); no bridge-wide outbound or peer allow.
    let forward_rules: &[&[&str]] = &[&[
        "-I",
        "FORWARD",
        "-o",
        BRIDGE_NAME,
        "-m",
        "conntrack",
        "--ctstate",
        "RELATED,ESTABLISHED",
        "-j",
        "ACCEPT",
    ]];
    let check_rules: &[&[&str]] = &[&[
        "-C",
        "FORWARD",
        "-o",
        BRIDGE_NAME,
        "-m",
        "conntrack",
        "--ctstate",
        "RELATED,ESTABLISHED",
        "-j",
        "ACCEPT",
    ]];
    for (check, add) in check_rules.iter().zip(forward_rules.iter()) {
        if !iptables_rule_exists(check).await {
            run_iptables(add).await?;
        }
    }
    // Fail-closed IPv4 FORWARD rules for `kata-br0`. Per-task allow chains are
    // inserted at position 1 (above these `-A` rules), and `RELATED,ESTABLISHED`
    // replies are inserted above them too. Appending explicit DROP rules ensures
    // guests cannot bypass per-task policy even on hosts whose default FORWARD
    // policy is ACCEPT (standard Linux without Docker).
    for direction in ["-i", "-o"] {
        if !iptables_rule_exists(&["-C", "FORWARD", direction, BRIDGE_NAME, "-j", "DROP"]).await {
            run_iptables(&["-A", "FORWARD", direction, BRIDGE_NAME, "-j", "DROP"]).await?;
        }
    }
    tracing::debug!("cni.iptables: FORWARD rules ensured for {BRIDGE_NAME}");
    Ok(())
}

/// Write a resolv.conf on the HOST for Kata VMs to bind-mount.
pub async fn write_resolv_conf() -> Result<(), String> {
    // The task chain opens port 53 to exactly these resolvers.
    let mut content: String = guest_policy()
        .resolvers()
        .iter()
        .map(|resolver| format!("nameserver {resolver}\n"))
        .collect();
    content.push_str("options ndots:0\n");
    let content = content.as_str();

    let status = host_command("mkdir", &["-p", "/var/lib/kata"])
        .status()
        .await
        .map_err(|e| format!("failed to create guest DNS directory: {e}"))?;
    if !status.success() {
        return Err(format!("failed to create guest DNS directory: {status}"));
    }

    // Write to host filesystem via nsenter.
    let output = host_command("tee", &[RESOLV_CONF_HOST_PATH])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn();

    match output {
        Ok(child) => match write_stdin_and_wait(child, content).await {
            Ok(o) if o.status.success() => {
                tracing::debug!(path = RESOLV_CONF_HOST_PATH, "cni.resolv: written");
                Ok(())
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                Err(format!("failed to write guest resolv.conf: {stderr}"))
            }
            Err(e) => Err(format!("failed to write guest resolv.conf: {e}")),
        },
        Err(e) => Err(format!("failed to spawn guest resolv.conf writer: {e}")),
    }
}

fn task_chain(container_id: &str) -> String {
    let suffix: String = container_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .rev()
        .take(24)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{TASK_CHAIN_PREFIX}{suffix}")
}

async fn guest_ipv4(container_id: &str) -> Result<String, String> {
    let output = host_command(
        IP_BIN,
        &[
            "netns",
            "exec",
            container_id,
            IP_BIN,
            "-4",
            "-o",
            "addr",
            "show",
            "dev",
            "eth0",
        ],
    )
    .output()
    .await
    .map_err(|e| format!("failed to inspect guest address: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to inspect guest address: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find(|part| part.contains('/') && part.bytes().any(|b| b == b'.'))
        .and_then(|cidr| cidr.split('/').next())
        .map(str::to_string)
        .ok_or_else(|| "CNI guest has no IPv4 address".to_string())
}

async fn install_task_policy(container_id: &str) -> Result<(), String> {
    let chain = task_chain(container_id);
    let source = format!("{}/32", guest_ipv4(container_id).await?);
    let proxy = guest_policy().proxy_addresses().await?;

    // Rebuild the task chain so retries are idempotent and cannot retain a
    // partially-installed allow policy.
    remove_task_policy(container_id).await;
    run_iptables(&["-N", &chain]).await?;
    for rule in guest_policy().chain_rules(&chain, &proxy) {
        let rule: Vec<&str> = rule.iter().map(String::as_str).collect();
        run_iptables(&rule).await?;
    }
    run_iptables(&[
        "-I",
        "FORWARD",
        "1",
        "-i",
        BRIDGE_NAME,
        "-s",
        &source,
        "-j",
        &chain,
    ])
    .await?;
    Ok(())
}

fn l2_table(container_id: &str) -> String {
    task_chain(container_id)
        .replace('-', "_")
        .to_ascii_lowercase()
}

/// CNI's MAC check alone still permits forged ARP sender IPs with the guest's
/// real MAC. Pin the IP and ARP sender as well, before any IP firewall rules.
fn l2_policy(container_id: &str, result: &serde_json::Value, ip: &str) -> Result<String, String> {
    let ip: std::net::Ipv4Addr = ip.parse().map_err(|_| "invalid CNI guest IPv4 address")?;
    let interfaces = result["interfaces"]
        .as_array()
        .ok_or("CNI result has no interfaces")?;
    let host = interfaces
        .iter()
        .find(|iface| {
            iface["sandbox"].as_str().is_none()
                && iface["name"]
                    .as_str()
                    .is_some_and(|name| name != BRIDGE_NAME)
        })
        .and_then(|iface| iface["name"].as_str())
        .ok_or("CNI result has no host veth")?;
    if host.is_empty()
        || host.len() > 15
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
    {
        return Err("invalid CNI host interface".to_string());
    }
    let mac = interfaces
        .iter()
        .find(|iface| iface["name"].as_str() == Some("eth0") && iface["sandbox"].as_str().is_some())
        .and_then(|iface| iface["mac"].as_str())
        .ok_or("CNI result has no guest MAC")?;
    if mac.len() != 17
        || !mac
            .split(':')
            .all(|part| part.len() == 2 && part.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("invalid CNI guest MAC".to_string());
    }
    let table = l2_table(container_id);
    Ok(format!(
        "table bridge {table} {{\n chain ingress {{\n type filter hook prerouting priority -300; policy accept;\n iifname \"{host}\" ether type != {{ ip, arp }} drop\n iifname \"{host}\" ether saddr != {mac} drop\n iifname \"{host}\" ether type arp arp saddr ether != {mac} drop\n iifname \"{host}\" ether type arp arp saddr ip != {ip} drop\n iifname \"{host}\" ether type ip ip saddr != {ip} drop\n }}\n}}\n"
    ))
}

async fn install_l2_policy(container_id: &str, result: &serde_json::Value) -> Result<(), String> {
    let policy = l2_policy(container_id, result, &guest_ipv4(container_id).await?)?;
    let child = host_command("nft", &["-f", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start bridge anti-spoofing: {error}"))?;
    let output = write_stdin_and_wait(child, &policy).await?;
    if !output.status.success() {
        return Err(format!(
            "bridge anti-spoofing failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

async fn remove_task_policy(container_id: &str) {
    let _ = host_command(
        "nft",
        &["delete", "table", "bridge", &l2_table(container_id)],
    )
    .output()
    .await;
    let chain = task_chain(container_id);
    remove_policy_chain(&chain).await;
}

async fn remove_policy_chain(chain: &str) {
    // Delete every jump to this chain (including a partial/retried setup).
    loop {
        let output = host_command(IPTABLES_BIN, &["-S", "FORWARD"])
            .output()
            .await;
        let Some(rule) = output.ok().filter(|o| o.status.success()).and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find(|line| line.split_whitespace().any(|part| part == chain))
                .map(str::to_string)
        }) else {
            break;
        };
        let mut args: Vec<&str> = rule.split_whitespace().collect();
        if args.first() == Some(&"-A") {
            args[0] = "-D";
        }
        if run_iptables(&args).await.is_err() {
            break;
        }
    }
    // Every setup clears the chain before creating it, so a missing chain is
    // the normal case; flushing it would only log "No chain" warnings.
    if iptables_rule_exists(&["-S", chain]).await {
        let _ = run_iptables(&["-F", chain]).await;
        let _ = run_iptables(&["-X", chain]).await;
    }
}

async fn iptables_rule_exists(args: &[&str]) -> bool {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend_from_slice(&["-w", "5"]);
    full.extend_from_slice(args);
    match host_command(IPTABLES_BIN, &full).output().await {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

async fn run_iptables(args: &[&str]) -> Result<(), String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend_from_slice(&["-w", "5"]);
    full.extend_from_slice(args);
    let output = host_command(IPTABLES_BIN, &full)
        .output()
        .await
        .map_err(|e| format!("iptables spawn failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(args = ?args, stderr = %stderr, "cni.iptables: rule failed");
        return Err(format!("iptables failed: {stderr}"));
    }
    Ok(())
}

async fn ip6tables_rule_exists(args: &[&str]) -> bool {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend_from_slice(&["-w", "5"]);
    full.extend_from_slice(args);
    match host_command(IP6TABLES_BIN, &full).output().await {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

async fn run_ip6tables(args: &[&str]) -> Result<(), String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend_from_slice(&["-w", "5"]);
    full.extend_from_slice(args);
    let output = host_command(IP6TABLES_BIN, &full)
        .output()
        .await
        .map_err(|e| format!("ip6tables spawn failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(args = ?args, stderr = %stderr, "cni.ip6tables: rule failed");
        return Err(format!("ip6tables failed: {stderr}"));
    }
    Ok(())
}

/// Force bridged (same-L2) frames through iptables/ip6tables. Without
/// `bridge-nf-call-*`, guest-to-guest traffic on kata-br0 is switched below
/// the FORWARD chain and every per-task policy is bypassed.
async fn ensure_bridge_netfilter() -> Result<(), String> {
    // Best-effort: the module may be built in or already loaded; the sysctl
    // checks below are what actually decide pass/fail.
    let _ = host_command("/usr/sbin/modprobe", &["br_netfilter"])
        .output()
        .await;

    for key in [
        "net.bridge.bridge-nf-call-iptables=1",
        "net.bridge.bridge-nf-call-ip6tables=1",
    ] {
        let output = host_command("/usr/sbin/sysctl", &["-w", key])
            .output()
            .await
            .map_err(|e| format!("failed to run sysctl {key}: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "failed to enable {key} (required for guest isolation): {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    Ok(())
}

/// Guests are IPv4-only (host-local IPAM, v4 NAT). Drop all IPv6 on the
/// bridge so self-assigned link-local addresses cannot bypass the v4-only
/// per-task policy, and drop bridge traffic addressed to the host itself.
async fn ensure_ipv6_blocked() -> Result<(), String> {
    // IPv4: guests route through the host but have no business talking TO it.
    if !iptables_rule_exists(&["-C", "INPUT", "-i", BRIDGE_NAME, "-j", "DROP"]).await {
        run_iptables(&["-I", "INPUT", "1", "-i", BRIDGE_NAME, "-j", "DROP"]).await?;
    }

    let ipv6_enabled = host_command("test", &["-e", "/proc/net/if_inet6"])
        .status()
        .await
        .map_err(|e| format!("failed to probe host IPv6 support: {e}"))?
        .success();
    if !ipv6_enabled {
        return Ok(());
    }

    for chain in ["FORWARD", "INPUT"] {
        for direction in ["-i", "-o"] {
            // INPUT has no -o match.
            if chain == "INPUT" && direction == "-o" {
                continue;
            }
            if !ip6tables_rule_exists(&["-C", chain, direction, BRIDGE_NAME, "-j", "DROP"]).await {
                run_ip6tables(&["-I", chain, "1", direction, BRIDGE_NAME, "-j", "DROP"]).await?;
            }
        }
    }
    Ok(())
}

/// Create a network namespace and run CNI ADD to set up bridge networking.
/// Returns the netns path on success.
pub async fn setup(container_id: &str) -> Result<String, String> {
    let ns_path = netns_path(container_id);

    // Make retries/restarts idempotent. No attempt runs under this ID: another
    // one is made only once the last has stopped.
    teardown(container_id, true).await;

    // Ensure the netns directory exists on the host.
    let status = host_command("mkdir", &["-p", NETNS_DIR])
        .status()
        .await
        .map_err(|e| format!("failed to create {NETNS_DIR}: {e}"))?;

    if !status.success() {
        return Err(format!("mkdir -p {NETNS_DIR} failed: {status}"));
    }

    // Create the netns in the host's mount namespace so Kata can see it.
    let status = host_command(IP_BIN, &["netns", "add", container_id])
        .status()
        .await
        .map_err(|e| format!("failed to run `{IP_BIN} netns add`: {e}"))?;

    if !status.success() {
        return Err(format!(
            "`{IP_BIN} netns add {container_id}` failed: {status}"
        ));
    }

    // Invoke the CNI bridge plugin with ADD in the host namespace.
    let bridge_bin = format!("{CNI_BIN_DIR}/bridge");
    let output = tokio::process::Command::new(NSENTER[0])
        .kill_on_drop(true)
        .args(&NSENTER[1..])
        .arg(&bridge_bin)
        .env("CNI_COMMAND", "ADD")
        .env("CNI_CONTAINERID", container_id)
        .env("CNI_NETNS", &ns_path)
        .env("CNI_IFNAME", "eth0")
        .env("CNI_PATH", CNI_BIN_DIR)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn CNI bridge plugin: {e}"))?;

    let output = write_stdin_and_wait(output, bridge_config()).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = host_command(IP_BIN, &["netns", "del", container_id])
            .status()
            .await;
        return Err(format!("CNI bridge ADD failed: {stderr}"));
    }

    if let Err(e) = install_task_policy(container_id).await {
        teardown(container_id, true).await;
        return Err(format!("failed to install public-only CNI policy: {e}"));
    }

    let l2_result = match serde_json::from_slice(&output.stdout) {
        Ok(result) => install_l2_policy(container_id, &result).await,
        Err(error) => Err(format!(
            "invalid CNI result for bridge anti-spoofing: {error}"
        )),
    };
    if let Err(error) = l2_result {
        teardown(container_id, true).await;
        return Err(error);
    }

    tracing::debug!(
        container_id = container_id,
        netns = %ns_path,
        "cni.setup.complete"
    );

    Ok(ns_path)
}

/// The calls of [`teardown`], which a test can't see otherwise.
#[cfg(test)]
pub(crate) static TEARDOWNS: parking_lot::Mutex<Vec<(String, bool)>> =
    parking_lot::Mutex::new(Vec::new());

/// Run CNI DEL, remove the network namespace, and then remove firewall/L2
/// rules. Destroying the netns/veth before dropping firewall rules ensures a
/// still-exiting VM never has an unprotected window. Best-effort; errors are
/// logged since this runs during cleanup.
///
/// `stopped` says that the box's VM no longer runs. One that may still run is
/// taken off the network all the same, but if that fails it keeps the
/// namespace and the rules, for the next cleanup to try again.
pub async fn teardown(container_id: &str, stopped: bool) {
    let ns_path = netns_path(container_id);

    #[cfg(test)]
    TEARDOWNS.lock().push((container_id.to_string(), stopped));

    // Whether the netns file is missing, in the host's namespace. A check that
    // can't run doesn't say so, and `nsenter` fails with 1, as `test` does.
    let missing = matches!(
        host_command("test", &["!", "-e", &ns_path]).status().await,
        Ok(s) if s.success()
    );

    if !missing {
        // CNI DEL — idempotent by spec.
        let bridge_bin = format!("{CNI_BIN_DIR}/bridge");
        let del_result = tokio::process::Command::new(NSENTER[0])
            .kill_on_drop(true)
            .args(&NSENTER[1..])
            .arg(&bridge_bin)
            .env("CNI_COMMAND", "DEL")
            .env("CNI_CONTAINERID", container_id)
            .env("CNI_NETNS", &ns_path)
            .env("CNI_IFNAME", "eth0")
            .env("CNI_PATH", CNI_BIN_DIR)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();

        let disconnected = match del_result {
            Ok(child) => match write_stdin_and_wait(child, bridge_config()).await {
                Ok(output) if !output.status.success() => {
                    tracing::warn!(
                        container_id = container_id,
                        status = %output.status,
                        stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                        "cni.del.nonzero"
                    );
                    false
                }
                Ok(_) => true,
                Err(e) => {
                    tracing::warn!(container_id = container_id, error = %e, "cni.del.failed");
                    false
                }
            },
            Err(e) => {
                tracing::warn!(container_id = container_id, error = %e, "cni.del.spawn_failed");
                false
            }
        };
        if !disconnected && !stopped {
            tracing::warn!(
                container_id,
                "cni.teardown: the box may still run, keeping its firewall rules"
            );
            return;
        }

        // Remove the netns before dropping firewall/L2 anti-spoofing rules.
        let _ = host_command(IP_BIN, &["netns", "del", container_id])
            .status()
            .await;
    }

    // Rules are independent of netns existence and must always be removed
    // (including after partial setup or a previous crash).
    remove_task_policy(container_id).await;

    tracing::debug!(container_id = container_id, "cni.teardown.complete");
}

/// Whether a network namespace, firewall chain or bridge table is of one of
/// the boxes in `records`.
fn in_use(name: &str, records: &HashSet<String>) -> bool {
    let id = name
        .strip_prefix("hkt_")
        .or_else(|| name.strip_prefix(TASK_CHAIN_PREFIX))
        .unwrap_or(name);
    records
        .iter()
        .any(|record| crate::executor::same_box(id, record))
}

fn stale_l2_tables(value: &serde_json::Value) -> Vec<&str> {
    value["nftables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let table = &entry["table"];
            let name = table["name"].as_str()?;
            let suffix = name.strip_prefix("hkt_")?;
            (table["family"] == "bridge"
                && !suffix.is_empty()
                && suffix.len() <= 24
                && suffix
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
            .then_some(name)
        })
        .collect()
}

/// Remove the network namespaces, CNI state and rules that an earlier worker
/// left. Called once at startup, before any task is admitted, so all of ours
/// are stale but those of the boxes that could not be removed: `records` has
/// the IDs of the container records that are left.
pub async fn cleanup_stale(records: &HashSet<String>) {
    if let Ok(output) = host_command("nft", &["-j", "list", "tables"])
        .output()
        .await
        && output.status.success()
        && let Ok(tables) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
    {
        let tables = stale_l2_tables(&tables).into_iter();
        for table in tables.filter(|table| !in_use(table, records)) {
            match host_command("nft", &["delete", "table", "bridge", table])
                .output()
                .await
            {
                Ok(output) if output.status.success() => {}
                Ok(output) => {
                    tracing::warn!(table, error = %String::from_utf8_lossy(&output.stderr), "cni.cleanup: failed to remove stale bridge table")
                }
                Err(error) => {
                    tracing::warn!(table, %error, "cni.cleanup: failed to remove stale bridge table")
                }
            }
        }
    }

    let rules = host_command(IPTABLES_BIN, &["-S"])
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
        .unwrap_or_default();
    for chain in rules.lines().filter_map(|line| {
        line.strip_prefix("-N ")
            .filter(|name| name.starts_with(TASK_CHAIN_PREFIX) && !in_use(name, records))
    }) {
        remove_policy_chain(chain).await;
    }

    let output = host_command(IP_BIN, &["netns", "list"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .await;

    let entries = match output {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(e) => {
            tracing::warn!(error = %e, "cni.cleanup: failed to list netns");
            return;
        }
    };

    let mut count = 0u32;
    for line in entries.lines() {
        // `ip netns list` outputs lines like "name (id: N)" — take the first word.
        let name = line.split_whitespace().next().unwrap_or("");
        if name.is_empty() {
            continue;
        }

        // Only clean up entries that look like hex container IDs (24 hex chars)
        // to avoid removing other system netns entries.
        let is_container_id = name.len() == 24 && name.chars().all(|c| c.is_ascii_hexdigit());
        let is_cni_test = name.starts_with("cnitest-");
        if !is_container_id && !is_cni_test || in_use(name, records) {
            continue;
        }

        tracing::debug!(netns = name, "cni.cleanup: removing stale netns");
        teardown(name, true).await;
        count += 1;
    }

    if count > 0 {
        tracing::debug!(count, "cni.cleanup: removed stale netns entries");
    } else {
        tracing::debug!("cni.cleanup: no stale netns entries found");
    }
}

pub(crate) async fn write_stdin_and_wait(
    mut child: tokio::process::Child,
    input: &str,
) -> Result<std::process::Output, String> {
    use tokio::io::AsyncWriteExt;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .await
            .map_err(|e| format!("failed to write to CNI stdin: {e}"))?;
        drop(stdin);
    }

    child
        .wait_with_output()
        .await
        .map_err(|e| format!("failed to wait for CNI plugin: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cni_result() -> serde_json::Value {
        serde_json::json!({"interfaces": [
            {"name": BRIDGE_NAME}, {"name": "veth123"},
            {"name": "eth0", "sandbox": "/run/netns/task", "mac": "02:00:00:00:00:11"}
        ]})
    }

    #[test]
    fn bridge_policy_pins_guest_identity_and_rejects_other_ethertypes() {
        let policy = l2_policy("0123456789abcdef01234567", &cni_result(), "10.88.0.2").unwrap();
        assert!(policy.contains("iifname \"veth123\" ether type != { ip, arp } drop"));
        assert!(policy.contains("ether saddr != 02:00:00:00:00:11 drop"));
        assert!(policy.contains("arp saddr ether != 02:00:00:00:00:11 drop"));
        assert!(policy.contains("arp saddr ip != 10.88.0.2 drop"));
        assert!(policy.contains("ip saddr != 10.88.0.2 drop"));
        assert_eq!(policy.matches("iifname \"veth123\"").count(), 5);
        assert!(l2_policy("id", &cni_result(), "::1").is_err());
        for host in ["", "0123456789abcdef", "veth\";accept"] {
            let mut result = cni_result();
            result["interfaces"][1]["name"] = host.into();
            assert!(l2_policy("id", &result, "10.88.0.2").is_err());
        }
        for mac in [
            "02:00:00:00:00",
            "02:00:00:00:00:gg",
            "02:00:00:00:00:11;accept",
        ] {
            let mut result = cni_result();
            result["interfaces"][2]["mac"] = mac.into();
            assert!(l2_policy("id", &result, "10.88.0.2").is_err());
        }
    }

    #[test]
    fn stale_bridge_cleanup_selects_only_owned_table_names() {
        let tables = serde_json::json!({"nftables": [
            {"metainfo": {}},
            {"table": {"family": "bridge", "name": "hkt_0123456789abcdef01234567"}},
            {"table": {"family": "ip", "name": "hkt_0123456789abcdef01234567"}},
            {"table": {"family": "bridge", "name": "someone_else"}},
            {"table": {"family": "bridge", "name": "hkt_"}},
            {"table": {"family": "bridge", "name": "hkt_bad;name"}}
        ]});
        assert_eq!(
            stale_l2_tables(&tables),
            vec!["hkt_0123456789abcdef01234567"]
        );
    }

    #[test]
    fn startup_keeps_the_network_of_a_box_that_could_not_be_removed() {
        let id = "0123456789abcdef01234567";
        let other = "0123456789abcdef89abcdef";
        // A box set up again has its own ID and the first attempt's network.
        for record in [id.to_string(), crate::executor::retry_container_id(id, 2)] {
            let records = HashSet::from([record]);
            for name in [id.to_string(), task_chain(id), l2_table(id)] {
                assert!(in_use(&name, &records), "{name}");
            }
            for name in [other.to_string(), task_chain(other), l2_table(other)] {
                assert!(!in_use(&name, &records), "{name}");
            }
        }
        assert!(!in_use(id, &HashSet::new()));
    }

    #[test]
    fn task_chains_are_stable_and_isolated() {
        let first = task_chain("0123456789abcdef01234567");
        let second = task_chain("0123456789abcdef89abcdef");
        assert_eq!(first, task_chain("0123456789abcdef01234567"));
        assert_ne!(first, second);
        assert!(first.len() <= 28);
    }
}
