//! Windows Firewall rules for ShareCraft, and the address the installer opens at the end.
//!
//! Rules are made only when something outside this computer must reach ShareCraft (D579,
//! D585): with HTTPS by ShareCraft itself, the rule "ShareCraft HTTPS" for TCP 443 and the
//! redirect port; with a proxy on another machine, the rule "ShareCraft proxy" for the listening
//! port, open to the proxy addresses only. Both are tied to `sharecraft-server.exe`, and only
//! rules with these names and that program are ever removed.
//!
//! The rules are worked out from the settings as `netsh` arguments on every system, so they are
//! tested on every system; running `netsh` is Windows only.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use crate::config::{DEFAULT_ADDR, DEFAULT_REDIRECT_ADDR, DEFAULT_TLS_ADDR};
use crate::settings_file::value_of;

/// The rule for HTTPS by ShareCraft itself.
pub const HTTPS_RULE: &str = "ShareCraft HTTPS";
/// The rule for a proxy on another machine.
pub const PROXY_RULE: &str = "ShareCraft proxy";
/// Every rule ShareCraft makes.
pub const RULE_NAMES: [&str; 2] = [HTTPS_RULE, PROXY_RULE];

/// The value of `name` in `values`, if it is set to something.
fn setting<'a>(values: &'a [(String, String)], name: &str) -> Option<&'a str> {
    value_of(values, name)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Whether ShareCraft serves HTTPS itself (`SHARECRAFT_TLS` is `acme` or `files`).
fn tls_on(values: &[(String, String)]) -> bool {
    setting(values, "SHARECRAFT_TLS").is_some_and(|mode| mode != "off")
}

/// The address ShareCraft listens on, as the server works it out.
fn listen_addr(values: &[(String, String)]) -> Option<SocketAddr> {
    let default = if tls_on(values) {
        DEFAULT_TLS_ADDR
    } else {
        DEFAULT_ADDR
    };
    setting(values, "SHARECRAFT_ADDR")
        .unwrap_or(default)
        .parse()
        .ok()
}

/// Where plain HTTP is redirected from, with HTTPS on: `None` for `off`.
fn redirect_addr(values: &[(String, String)]) -> Option<SocketAddr> {
    match setting(values, "SHARECRAFT_REDIRECT_ADDR") {
        Some("off") => None,
        Some(value) => value.parse().ok(),
        None => DEFAULT_REDIRECT_ADDR.parse().ok(),
    }
}

/// Whether `entry` of `SHARECRAFT_TRUSTED_PROXIES` (an address or a range) is on this computer.
fn on_this_computer(entry: &str) -> bool {
    entry
        .split('/')
        .next()
        .and_then(|ip| ip.trim().parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback())
}

/// The `netsh` arguments that add the rule `name` for TCP `ports`, for the program `exe`, from
/// `remote` addresses only when given.
fn add_rule(name: &str, ports: &str, exe: &Path, remote: Option<&str>) -> Vec<String> {
    let mut rule: Vec<String> = ["advfirewall", "firewall", "add", "rule"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    rule.extend([
        format!("name={name}"),
        "dir=in".to_owned(),
        "action=allow".to_owned(),
        "protocol=TCP".to_owned(),
        format!("localport={ports}"),
        format!("program={}", exe.display()),
        "profile=any".to_owned(),
        "enable=yes".to_owned(),
    ]);
    if let Some(remote) = remote {
        rule.push(format!("remoteip={remote}"));
    }
    rule
}

/// The `netsh` arguments that remove the rules called `name` for the program `exe`, and no
/// other rule.
#[must_use]
pub fn delete_rule(name: &str, exe: &Path) -> Vec<String> {
    vec![
        "advfirewall".to_owned(),
        "firewall".to_owned(),
        "delete".to_owned(),
        "rule".to_owned(),
        format!("name={name}"),
        format!("program={}", exe.display()),
    ]
}

/// The firewall rules the settings `values` need, for the program `exe`, as `netsh` argument
/// lists: none when ShareCraft is reached from this computer only.
///
/// With HTTPS by ShareCraft itself ("ShareCraft HTTPS"): the listening port (443 unless
/// `SHARECRAFT_ADDR` says otherwise) and the redirect port (80 unless
/// `SHARECRAFT_REDIRECT_ADDR` says otherwise or is `off`). Without it, when ShareCraft listens
/// beyond this computer for proxies on other machines ("ShareCraft proxy"): the listening port,
/// open to those proxies only. Ports on a loopback address and proxies on this computer need no
/// rule.
#[must_use]
pub fn firewall_rules(values: &[(String, String)], exe: &Path) -> Vec<Vec<String>> {
    let outside = |addr: &SocketAddr| !addr.ip().is_loopback();
    let mut rules = Vec::new();
    if tls_on(values) {
        let mut ports: Vec<u16> = Vec::new();
        for addr in [listen_addr(values), redirect_addr(values)]
            .into_iter()
            .flatten()
            .filter(outside)
        {
            if !ports.contains(&addr.port()) {
                ports.push(addr.port());
            }
        }
        if !ports.is_empty() {
            let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
            rules.push(add_rule(HTTPS_RULE, &ports.join(","), exe, None));
        }
    } else if let Some(addr) = listen_addr(values).filter(outside) {
        let proxies: Vec<&str> = setting(values, "SHARECRAFT_TRUSTED_PROXIES")
            .map(|list| {
                list.split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty() && !on_this_computer(entry))
                    .collect()
            })
            .unwrap_or_default();
        if !proxies.is_empty() {
            rules.push(add_rule(
                PROXY_RULE,
                &addr.port().to_string(),
                exe,
                Some(&proxies.join(",")),
            ));
        }
    }
    rules
}

/// The address to open in a browser on this computer once ShareCraft runs: the public address
/// when there is one, else the listening address, with an address that means every address
/// replaced by this computer's own.
#[must_use]
pub fn open_address(values: &[(String, String)]) -> String {
    if let Some(public) = setting(values, "SHARECRAFT_PUBLIC_URL") {
        return public.to_owned();
    }
    let scheme = if tls_on(values) { "https" } else { "http" };
    let Some(mut addr) = listen_addr(values).or_else(|| DEFAULT_ADDR.parse().ok()) else {
        return format!("{scheme}://{DEFAULT_ADDR}");
    };
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => IpAddr::from([127, 0, 0, 1]),
            IpAddr::V6(_) => IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
        });
    }
    format!("{scheme}://{addr}")
}

/// What one rule's `netsh add` arguments say, for the log: its name and ports, never the
/// addresses from the settings file.
#[cfg(windows)]
fn described(rule: &[String]) -> String {
    let field = |key: &str| {
        rule.iter()
            .find_map(|arg| arg.strip_prefix(key))
            .unwrap_or("?")
            .to_owned()
    };
    format!("{} (TCP {})", field("name="), field("localport="))
}

/// What `netsh` did: whether it succeeded, its exit code and what it printed.
#[cfg(windows)]
struct Ran {
    success: bool,
    code: Option<i32>,
    output: String,
}

/// Runs `netsh` with `args`.
#[cfg(windows)]
fn netsh(args: &[String]) -> Result<Ran, String> {
    std::process::Command::new("netsh.exe")
        .args(args)
        .output()
        .map(|done| Ran {
            success: done.status.success(),
            code: done.status.code(),
            output: format!(
                "{}{}",
                String::from_utf8_lossy(&done.stdout).trim(),
                String::from_utf8_lossy(&done.stderr).trim()
            ),
        })
        .map_err(|e| format!("cannot run netsh: {e}"))
}

/// Whether the output of `netsh advfirewall firewall show rule ... verbose` lists a rule for
/// the program `exe` (the path is shown as it is, in every language of Windows).
#[must_use]
pub fn lists_program(shown: &str, exe: &Path) -> bool {
    let exe = exe.display().to_string().to_lowercase();
    !exe.is_empty() && shown.to_lowercase().contains(&exe)
}

/// Removes ShareCraft's rules for the program `exe`. One that is not there is passed over; a
/// rule with one of the names but another program is left alone. If a rule of ours is still
/// there after `netsh` was asked to remove it, that is an error, with what `netsh` said.
#[cfg(windows)]
pub(super) fn remove_rules(exe: &Path, steps: &mut super::Steps) -> Result<(), String> {
    for name in RULE_NAMES {
        let deleted = netsh(&delete_rule(name, exe))?;
        if deleted.success {
            steps.note(&format!("removed firewall rule {name}"));
            continue;
        }
        // netsh fails when no rule matches; the rules of that name, shown in full, say whether
        // one for this program is still there, by its path rather than by netsh's words.
        let shown = netsh(&[
            "advfirewall".to_owned(),
            "firewall".to_owned(),
            "show".to_owned(),
            "rule".to_owned(),
            format!("name={name}"),
            "verbose".to_owned(),
        ])?;
        if !shown.success {
            steps.note(&format!("no firewall rule {name} to remove"));
        } else if lists_program(&shown.output, exe) {
            return Err(format!(
                "netsh could not remove firewall rule {name} for {} (exit code {}): {}",
                exe.display(),
                deleted
                    .code
                    .map_or_else(|| "none".to_owned(), |code| code.to_string()),
                deleted.output
            ));
        } else {
            steps.note(&format!(
                "firewall rule {name} is for another program; it is left alone"
            ));
        }
    }
    Ok(())
}
/// Replaces ShareCraft's rules for the program `exe` with those the settings `values` need, as
/// the `firewall` action does for this program.
///
/// # Errors
/// If `netsh` cannot be run or refuses a rule.
#[cfg(windows)]
pub fn set_firewall(values: &[(String, String)], exe: &Path) -> Result<(), String> {
    set_rules(values, exe, &mut super::Steps::new("firewall"))
}

/// Removes ShareCraft's rules for the program `exe`, as `unregister` does for this program.
///
/// # Errors
/// If `netsh` cannot be run.
#[cfg(windows)]
pub fn remove_firewall(exe: &Path) -> Result<(), String> {
    remove_rules(exe, &mut super::Steps::new("unregister"))
}

/// Replaces ShareCraft's rules for the program `exe` with those the settings `values` need.
#[cfg(windows)]
pub(super) fn set_rules(
    values: &[(String, String)],
    exe: &Path,
    steps: &mut super::Steps,
) -> Result<(), String> {
    remove_rules(exe, steps)?;
    let rules = firewall_rules(values, exe);
    if rules.is_empty() {
        steps.note("no firewall rule is needed: ShareCraft is reached from this computer only");
    }
    for rule in rules {
        if !netsh(&rule)?.success {
            return Err(format!(
                "netsh could not add firewall rule {}",
                described(&rule)
            ));
        }
        steps.note(&format!("added firewall rule {}", described(&rule)));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Program Files\ShareCraft\sharecraft-server.exe";

    fn values(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn rules(list: &[(&str, &str)]) -> Vec<Vec<String>> {
        firewall_rules(&values(list), Path::new(EXE))
    }

    /// Whether `rule` holds every one of `args`.
    fn holds(rule: &[String], args: &[&str]) -> bool {
        args.iter().all(|arg| rule.iter().any(|have| have == arg))
    }

    fn port_list(rule: &[String]) -> &str {
        rule.iter()
            .find_map(|arg| arg.strip_prefix("localport="))
            .unwrap()
    }

    #[test]
    fn install_windows_firewall_no_rule_when_only_this_computer_reaches_sharecraft() {
        assert!(rules(&[]).is_empty());
        assert!(
            rules(&[
                ("SHARECRAFT_TLS", "off"),
                ("SHARECRAFT_ADDR", "127.0.0.1:8787")
            ])
            .is_empty()
        );
        // Proxies on this computer only (a tunnel, as on melli).
        assert!(
            rules(&[
                ("SHARECRAFT_ADDR", "0.0.0.0:8787"),
                ("SHARECRAFT_TRUSTED_PROXIES", "127.0.0.1,::1"),
            ])
            .is_empty()
        );
        // Proxies elsewhere, but listening on this computer only: nothing can reach it.
        assert!(
            rules(&[
                ("SHARECRAFT_ADDR", "127.0.0.1:8787"),
                ("SHARECRAFT_TRUSTED_PROXIES", "10.0.0.5"),
            ])
            .is_empty()
        );
    }

    #[test]
    fn install_windows_firewall_https_rule() {
        let acme = rules(&[("SHARECRAFT_TLS", "acme")]);
        assert_eq!(acme.len(), 1, "{acme:?}");
        let rule = acme.first().unwrap();
        assert!(
            holds(
                rule,
                &[
                    "advfirewall",
                    "firewall",
                    "add",
                    "rule",
                    "name=ShareCraft HTTPS",
                    "dir=in",
                    "action=allow",
                    "protocol=TCP",
                    "localport=443,80",
                    &format!("program={EXE}"),
                ]
            ),
            "{rule:?}"
        );
        assert!(
            !rule.iter().any(|arg| arg.starts_with("remoteip=")),
            "{rule:?}"
        );

        let files = rules(&[
            ("SHARECRAFT_TLS", "files"),
            ("SHARECRAFT_REDIRECT_ADDR", "off"),
        ]);
        assert_eq!(files.len(), 1);
        assert_eq!(port_list(files.first().unwrap()), "443");

        let other = rules(&[
            ("SHARECRAFT_TLS", "acme"),
            ("SHARECRAFT_REDIRECT_ADDR", "0.0.0.0:8080"),
        ]);
        assert_eq!(port_list(other.first().unwrap()), "443,8080");

        // A listening address of its own, and no doubled port.
        let own = rules(&[
            ("SHARECRAFT_TLS", "acme"),
            ("SHARECRAFT_ADDR", "0.0.0.0:8443"),
            ("SHARECRAFT_REDIRECT_ADDR", "0.0.0.0:8443"),
        ]);
        assert_eq!(port_list(own.first().unwrap()), "8443");
    }

    #[test]
    fn install_windows_firewall_proxy_rule_opens_to_the_proxies_only() {
        let proxy = rules(&[
            ("SHARECRAFT_ADDR", "0.0.0.0:8787"),
            ("SHARECRAFT_TRUSTED_PROXIES", "10.0.0.5, 10.0.0.6"),
        ]);
        assert_eq!(proxy.len(), 1, "{proxy:?}");
        let rule = proxy.first().unwrap();
        assert!(
            holds(
                rule,
                &[
                    "name=ShareCraft proxy",
                    "protocol=TCP",
                    "localport=8787",
                    "remoteip=10.0.0.5,10.0.0.6",
                    &format!("program={EXE}"),
                ]
            ),
            "{rule:?}"
        );
        // Ranges are kept; the proxies on this computer are left out.
        let mixed = rules(&[
            ("SHARECRAFT_ADDR", "0.0.0.0:8787"),
            ("SHARECRAFT_TRUSTED_PROXIES", "127.0.0.1, 10.1.0.0/16,::1"),
        ]);
        assert!(
            holds(mixed.first().unwrap(), &["remoteip=10.1.0.0/16"]),
            "{mixed:?}"
        );
    }

    #[test]
    fn install_windows_firewall_removal_names_the_rule_and_the_program() {
        assert_eq!(
            delete_rule(HTTPS_RULE, Path::new(EXE)),
            [
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                "name=ShareCraft HTTPS",
                &format!("program={EXE}"),
            ]
        );
    }

    #[test]
    fn install_windows_firewall_a_rule_is_ours_by_its_program_path() {
        let shown = "Rule Name:   ShareCraft HTTPS\r\n----\r\nProgram:   c:\\program files\\sharecraft\\SHARECRAFT-SERVER.EXE\r\n";
        assert!(lists_program(shown, Path::new(EXE)));
        let other =
            "Rule Name:   ShareCraft HTTPS\r\nProgram:   C:\\Windows\\System32\\notepad.exe\r\n";
        assert!(!lists_program(other, Path::new(EXE)));
        assert!(!lists_program(shown, Path::new("")));
    }

    #[test]
    fn install_windows_open_address() {
        assert_eq!(
            open_address(&values(&[
                ("SHARECRAFT_PUBLIC_URL", "https://share.example.com"),
                ("SHARECRAFT_ADDR", "0.0.0.0:443"),
            ])),
            "https://share.example.com"
        );
        assert_eq!(
            open_address(&values(&[("SHARECRAFT_ADDR", "127.0.0.1:8787")])),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            open_address(&values(&[("SHARECRAFT_ADDR", "0.0.0.0:8787")])),
            "http://127.0.0.1:8787"
        );
        assert_eq!(open_address(&[]), "http://127.0.0.1:8787");
        assert_eq!(
            open_address(&values(&[("SHARECRAFT_ADDR", "[::]:8787")])),
            "http://[::1]:8787"
        );
    }
}
