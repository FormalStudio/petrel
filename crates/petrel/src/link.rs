//! The Mac's connection to Apple, over which every message arrives.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use petrel_proto::{Link, Millis};

use crate::journal::now;

const APSCTL: &str = "/System/Library/PrivateFrameworks/ApplePushService.framework/apsctl";
/// The sandbox of `apsd` lets it read this domain and its own, and it asks for these keys here.
const DOMAIN: &str = "/Library/Preferences/.GlobalPreferences";
/// The longest pause between two pings, which `apsd` otherwise tries to make longer and longer.
const SETTING: &str = "PCForceDemoMaxHBI";
/// Routers were seen to drop a connection that was idle for ten minutes, and none under seven.
const SECONDS: u32 = 240;

pub fn read() -> Link {
    let output = Command::new(APSCTL).arg("status").output();
    let (connected, since) =
        output.ok().and_then(|output| parse(&String::from_utf8_lossy(&output.stdout), now())).unzip();
    Link { connected, since: since.flatten(), protected: is_protected(Path::new(&format!("{DOMAIN}.plist"))) }
}

/// Whether two readings say the same. The time of a connection is told as its age, which is not exact.
pub fn is_same(a: &Link, b: &Link) -> bool {
    let near = match (a.since, b.since) {
        (Some(a), Some(b)) => (a - b).abs() < 5000,
        (a, b) => a == b,
    };
    near && a.connected == b.connected && a.protected == b.protected
}

fn is_protected(preferences: &Path) -> bool {
    let value = plist::Value::from_file(preferences).ok();
    let longest = value.as_ref().and_then(|value| value.as_dictionary()?.get(SETTING)?.as_unsigned_integer());
    longest.is_some_and(|seconds| (1..=300).contains(&seconds))
}

/// Reads whether the connection of the production environment is up, and since when.
fn parse(status: &str, now: Millis) -> Option<(bool, Option<Millis>)> {
    let mut lines = status
        .lines()
        .map(|line| line.split_once(':').map_or((line.trim(), ""), |(name, value)| (name.trim(), value.trim())))
        .skip_while(|line| *line != ("connection environment", "production"))
        .skip(1)
        .take_while(|(name, _)| *name != "connection environment" && *name != "application port name");
    let (_, connected) = lines.find(|(name, _)| *name == "connection status")?;
    let age = lines.find(|(name, _)| *name == "connection time").and_then(|(_, value)| {
        let (_, age) = value.rsplit_once('(')?;
        age.split_once(' ')?.0.parse::<f64>().ok()
    });
    let connected = connected == "Yes";
    Some((connected, age.filter(|_| connected).map(|age| now - (age * 1000.0) as Millis)))
}

fn run(program: &str, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program).args(arguments).output().with_context(|| format!("{program} did not start"))?;
    ensure!(output.status.success(), "{program}: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn need_root() -> Result<()> {
    // SAFETY: it only returns a number.
    ensure!(unsafe { libc::geteuid() } == 0, "this changes a setting of the system: run it with sudo");
    Ok(())
}

pub fn set_up() -> Result<()> {
    need_root()?;
    run("/usr/bin/defaults", &["write", DOMAIN, SETTING, "-int", &SECONDS.to_string()])?;
    restart()?;
    println!("The Mac now pings Apple at least every {SECONDS} seconds. Check it with: petrel link status");
    Ok(())
}

pub fn undo() -> Result<()> {
    need_root()?;
    if run("/usr/bin/defaults", &["read", DOMAIN, SETTING]).is_ok() {
        run("/usr/bin/defaults", &["delete", DOMAIN, SETTING])?;
    }
    restart()?;
    println!("The Mac pings Apple the way it did before.");
    Ok(())
}

/// `apsd` reads its settings when it starts. launchd starts it again at once.
fn restart() -> Result<()> {
    // Each iOS simulator has an apsd too. Those do not run as root.
    let found = run("/usr/bin/pgrep", &["-x", "-U", "0", "apsd"])?;
    let mut ids = found.split_whitespace();
    let (Some(id), None) = (ids.next(), ids.next()) else { bail!("apsd was not found") };
    run("/bin/kill", &[id]).map(drop)
}

pub fn print_status() -> Result<()> {
    let link = read();
    let state = match link.connected {
        Some(true) => "up",
        Some(false) => "down",
        None => "unknown",
    };
    let age = link.since.map(|since| Duration::from_secs(((now() - since) / 1000).max(0) as u64));
    println!("Connection to Apple: {state}{}", age.map_or(String::new(), |age| format!(", for {} s", age.as_secs())));
    println!("Short ping set up:   {}", if link.protected { "yes" } else { "no (sudo petrel link setup)" });
    let predicate = "process == \"apsd\" AND eventMessage CONTAINS \"{keep alive interval = \"";
    let log = run("/usr/bin/log", &["show", "--last", "30m", "--style", "compact", "--predicate", predicate])?;
    let interval = log.lines().rev().find_map(|line| {
        // The one for developers' apps has a line of its own.
        let (_, after) = line.split_once("(push.apple.com)")?.1.split_once("keep alive interval = ")?;
        let digits = after.split(|c: char| !c.is_ascii_digit()).next()?;
        Some(digits.to_owned()).filter(|digits| !digits.is_empty() && digits != "0")
    });
    println!(
        "Ping in use:         {}",
        interval.map_or("not in the log".to_owned(), |seconds| format!("every {seconds} s"))
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS: &str = "connection environment:      development
   connection status:                         No
connection environment:                       production
   connection status:                         Yes
      enabled:                                Yes
         noncellular connected:               Yes
            server port:                      5223
            connection time:                  23 Dec 2026 at 14:23:43 (809.39 seconds ago)
      application port name:                  com.apple.seld.aps
         persistent connection created:       23 Dec 2026 at 14:23:13 (839.62 seconds ago)
";

    #[test]
    fn only_the_production_connection_counts() {
        assert_eq!(parse(STATUS, 1_000_000), Some((true, Some(1_000_000 - 809_390))));
        let down = STATUS.replacen("Yes", "No", 1);
        assert_eq!(parse(&down, 1_000_000), Some((false, None)));
        assert_eq!(parse("daemon status: Running", 0), None);
    }
}
