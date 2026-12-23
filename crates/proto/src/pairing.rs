use std::fmt;
use std::str::FromStr;

/// What a client needs to reach a server and to know that it is the right one:
/// `petrel://host:port/#token.fingerprint`.
///
/// The part after `#` is a secret. `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq)]
pub struct Pairing {
    /// `host:port`, with an IPv6 address in brackets.
    pub address: String,
    pub token: String,
    /// The SHA-256 of the server's certificate in DER.
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairingError(&'static str);

impl fmt::Display for PairingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PairingError {}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing").field("address", &self.address).finish_non_exhaustive()
    }
}

impl fmt::Display for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "petrel://{}/#{}.", self.address, self.token)?;
        self.fingerprint.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl FromStr for Pairing {
    type Err = PairingError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let rest = s.trim().strip_prefix("petrel://").ok_or(PairingError("a pairing link starts with petrel://"))?;
        let (address, secret) = rest.split_once("/#").ok_or(PairingError("the pairing link is cut off"))?;
        let (token, hex) = secret.rsplit_once('.').ok_or(PairingError("the pairing link is cut off"))?;
        if address.is_empty() || token.is_empty() {
            return Err(PairingError("the pairing link is cut off"));
        }
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(PairingError("the pairing link is cut off"));
        }
        let mut fingerprint = [0; 32];
        for (byte, digits) in fingerprint.iter_mut().zip(hex.as_bytes().chunks(2)) {
            let digits = std::str::from_utf8(digits).map_err(|_| PairingError("the pairing link is damaged"))?;
            *byte = u8::from_str_radix(digits, 16).map_err(|_| PairingError("the pairing link is damaged"))?;
        }
        Ok(Self { address: address.to_owned(), token: token.to_owned(), fingerprint })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_reads_back_and_debug_keeps_its_secret() {
        let pairing = Pairing { address: "[fd7a::1]:7337".into(), token: "s3cr3t".into(), fingerprint: [0xab; 32] };
        assert_eq!(pairing.to_string().parse::<Pairing>().unwrap(), pairing);
        assert!(!format!("{pairing:?}").contains("s3cr3t"));
    }

    #[test]
    fn a_damaged_link_is_refused() {
        let good = Pairing { address: "mac:7337".into(), token: "t".into(), fingerprint: [1; 32] }.to_string();
        for bad in [
            "",
            "https://mac:7337/#t.00",
            &good[..good.len() - 1],
            &good.replace("mac:7337", ""),
            &good.replace("01", "é"),
        ] {
            assert!(bad.parse::<Pairing>().is_err(), "{bad}");
        }
    }
}
