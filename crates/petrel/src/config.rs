use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use petrel_proto::{DEFAULT_PORT, Pairing};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// `config.toml`. Everything has a default, and the file need not exist.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where to listen. Every interface by default.
    pub listen: Option<std::net::SocketAddr>,
    /// The name clients reach this Mac by, for `petrel pair`.
    pub host: Option<String>,
    /// A certificate and key in PEM to use instead of the one Petrel makes.
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    /// The places on this Mac and in its network that webhooks may go to, as `host:port`.
    pub webhook_hosts: Vec<String>,
}

/// Where Messages can read a file, in the home directory. A folder for each send.
pub const OUTGOING: &str = "Library/Messages/Attachments/Petrel";

/// Where everything is.
#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
        let data = std::env::var_os("PETREL_DIR")
            .map_or_else(|| home.join("Library/Application Support/Petrel"), PathBuf::from);
        Self::at(home, data)
    }

    pub fn at(home: PathBuf, data: PathBuf) -> Result<Self> {
        let paths = Self { cache: data.join("cache"), home, data };
        for folder in [&paths.data, &paths.cache, &paths.uploads()] {
            private_folder(folder)?;
        }
        Ok(paths)
    }

    pub fn messages(&self) -> PathBuf {
        self.home.join("Library/Messages/chat.db")
    }

    pub fn journal(&self) -> PathBuf {
        self.data.join("petrel.db")
    }

    pub fn uploads(&self) -> PathBuf {
        self.data.join("uploads")
    }

    /// Messages may not read files from everywhere. It may from its own folder.
    pub fn outgoing(&self) -> PathBuf {
        self.home.join(OUTGOING)
    }

    pub fn config(&self) -> Result<Config> {
        let path = self.data.join("config.toml");
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("{} is not valid", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(error) => Err(error).with_context(|| format!("{} cannot be read", path.display())),
        }
    }
}

pub fn private_folder(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(0o700)))
        .with_context(|| format!("{} cannot be made", path.display()))
}

/// The contents of a file only the owner can read, made with `make` when it is not there yet.
fn secret_file(path: &Path, make: impl FnOnce() -> Result<String>) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => return Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("{} cannot be read", path.display())),
    }
    let text = make()?;
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(text)
}

/// 32 random bytes as text.
pub fn random_secret() -> String {
    BASE64_URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// How clients know this server, and it knows them.
pub struct Identity {
    pub token: String,
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
}

impl Identity {
    pub fn load(paths: &Paths, config: &Config) -> Result<Self> {
        let token = secret_file(&paths.data.join("token"), || Ok(random_secret()))?.trim().to_owned();
        anyhow::ensure!(!token.is_empty(), "the token file is empty");
        let (chain, key) = match (&config.cert, &config.key) {
            (Some(cert), Some(key)) => (fs::read_to_string(cert)?, fs::read_to_string(key)?),
            (None, None) => {
                // One file, so that a crash cannot leave a certificate with another one's key.
                let both = secret_file(&paths.data.join("identity.pem"), make_certificate)?;
                (both.clone(), both)
            }
            _ => anyhow::bail!("the config has only one of cert and key"),
        };
        let chain = CertificateDer::pem_slice_iter(chain.as_bytes()).collect::<Result<Vec<_>, _>>()?;
        anyhow::ensure!(!chain.is_empty(), "there is no certificate in the certificate file");
        Ok(Self { token, chain, key: PrivateKeyDer::from_pem_slice(key.as_bytes())? })
    }

    pub fn pairing(&self, address: String) -> Pairing {
        Pairing { address, token: self.token.clone(), fingerprint: Sha256::digest(&self.chain[0]).into() }
    }

    pub fn tls(&self) -> Result<rustls::ServerConfig> {
        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(self.chain.clone(), self.key.clone_key())?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(config)
    }
}

fn make_certificate() -> Result<String> {
    let mut params = rcgen::CertificateParams::new(vec!["petrel".to_owned()])?;
    // Clients pin it, so an end date would only break them.
    params.not_after = rcgen::date_time_ymd(4096, 1, 1);
    let key = rcgen::KeyPair::generate()?;
    Ok(params.self_signed(&key)?.pem() + &key.serialize_pem())
}

pub fn port(config: &Config) -> u16 {
    config.listen.map_or(DEFAULT_PORT, |listen| listen.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_made_once_and_kept_to_the_owner() {
        let dir = std::env::temp_dir().join(format!("petrel-test-{}", uuid::Uuid::new_v4()));
        let paths = Paths::at(dir.clone(), dir.join("data")).unwrap();
        let load = || Identity::load(&paths, &Config::default()).unwrap().pairing("mac:7337".into());
        assert_eq!(load(), load());
        for file in ["token", "identity.pem"] {
            let mode = fs::metadata(paths.data.join(file)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
