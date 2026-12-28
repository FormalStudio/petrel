//! The Mac shares its ports across login sessions. Each account owns its listener and pairing address.
use std::fs::{self, File};
use std::io::ErrorKind;
use std::net::{Ipv6Addr, TcpListener};

use anyhow::{Context, Result, ensure};
use petrel_proto::DEFAULT_PORT;

use crate::config::{Config, Paths};

/// Keep another copy of this user's server from starting a second watcher and outbox.
pub fn lock(paths: &Paths) -> Result<File> {
    let file = File::create(paths.data.join("serve.lock"))?;
    file.try_lock().context("cannot lock this account's Petrel directory, is Petrel already running?")?;
    Ok(file)
}

fn saved(paths: &Paths) -> Result<Option<u16>> {
    match fs::read_to_string(paths.data.join("port")) {
        Ok(text) => {
            let port = text.trim().parse().context("invalid saved Petrel port")?;
            ensure!(port != 0, "invalid saved Petrel port");
            Ok(Some(port))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn pairing_port(paths: &Paths, config: &Config) -> Result<u16> {
    if let Some(address) = config.listen.filter(|a| a.port() != 0) {
        return Ok(address.port());
    }
    saved(paths)?.context("start Petrel once before pairing so it can choose its port")
}

pub fn bind(paths: &Paths, config: &Config) -> Result<TcpListener> {
    let listener = match config.listen {
        Some(address) => TcpListener::bind(address).with_context(|| format!("{address} cannot be used"))?,
        None => automatic(saved(paths)?, DEFAULT_PORT)?,
    };
    if config.listen.is_none_or(|a| a.port() == 0) {
        // Pairing can run while the server is starting. Publish only a complete port number.
        let temp = paths.data.join("port.new");
        fs::write(&temp, listener.local_addr()?.port().to_string())?;
        fs::rename(temp, paths.data.join("port"))?;
    }
    Ok(listener)
}

fn automatic(previous: Option<u16>, first: u16) -> Result<TcpListener> {
    // Bind once and hand this very socket to the HTTP server. No gap for a competing login.
    for port in previous.into_iter().chain(first..=first.saturating_add(31)) {
        match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)) {
            Ok(socket) => return Ok(socket),
            Err(e) if e.kind() == ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("no free Petrel port near {first}, set listen in config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Paths {
        let home = std::env::temp_dir().join(format!("petrel-test-{}", uuid::Uuid::new_v4()));
        Paths::at(home.clone(), home.join("data")).unwrap()
    }

    #[test]
    fn accounts_keep_their_own_listeners_and_pairing_ports() {
        let one = account();
        let two = account();
        let config = Config::default();
        let guard = lock(&one).unwrap();
        assert!(lock(&one).is_err());
        let _other = lock(&two).unwrap();
        assert!(pairing_port(&two, &config).is_err());
        let a = bind(&one, &config).unwrap();
        let b = bind(&two, &config).unwrap();
        let first = a.local_addr().unwrap().port();
        let second = b.local_addr().unwrap().port();
        assert_ne!(first, second);
        assert_eq!(pairing_port(&one, &config).unwrap(), first);
        assert_eq!(pairing_port(&two, &config).unwrap(), second);
        drop((a, b, guard));
        let _again = lock(&one).unwrap();
        // The default is free again, but the second user's clients still expect the same port.
        let restarted = bind(&two, &config).unwrap();
        assert_eq!(restarted.local_addr().unwrap().port(), second);
        let moved = bind(&one, &Config { listen: Some(restarted.local_addr().unwrap()), ..Config::default() });
        assert!(moved.is_err());
        assert_eq!(pairing_port(&one, &config).unwrap(), first);
        fs::remove_dir_all(one.home).unwrap();
        fs::remove_dir_all(two.home).unwrap();
    }

    #[test]
    fn explicit_listen_is_authoritative_even_when_a_port_was_saved() {
        let paths = account();
        let mut config = Config { listen: Some("[::1]:0".parse().unwrap()), ..Config::default() };
        let listener = bind(&paths, &config).unwrap();
        let actual = listener.local_addr().unwrap();
        assert!(actual.ip().is_loopback());
        assert_eq!(pairing_port(&paths, &config).unwrap(), actual.port());
        config.listen = Some("127.0.0.1:8123".parse().unwrap());
        assert_eq!(pairing_port(&paths, &config).unwrap(), 8123);
        fs::remove_dir_all(paths.home).unwrap();
    }
}
