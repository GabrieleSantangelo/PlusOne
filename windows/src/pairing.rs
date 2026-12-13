//! Pairing with a tablet, as plusone/link/link.py does it on Linux: TLS 1.3
//! to the app's pairing port, each side presenting its self-signed
//! certificate; a hello each way; then, while the tablet's user holds
//! "Pair a new PC" open, the app commits to a random number, learns ours,
//! reveals its own, and both screens show the same six digits made of the
//! two certificates and the two numbers. The user confirms on both; each
//! side remembers the other's certificate (paired.json here).
//!
//! Messages (android/.../Wire.kt): a 4-byte big-endian length and a JSON
//! object.

use crate::config;
use ring::digest::{digest, SHA256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::pki_types::pem::PemObject;
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

pub const PROTOCOL: u64 = 3;
/// The app's pairing port (LinkServer.kt PORT), unless it was taken.
pub const APP_PORT: u16 = 47236;
const UNPAIRED_HEADER: usize = 4096;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

/// Six digits from two certificates (DER, in either order) and the PC's and
/// the app's random numbers (trust.py pairing_code, Identity.kt pairingCode).
pub fn pairing_code(a: &[u8], b: &[u8], ours: &[u8], theirs: &[u8]) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    let all = [first, second, ours, theirs].concat();
    let d = digest(&SHA256, &all);
    let n = u32::from_be_bytes([d.as_ref()[0], d.as_ref()[1], d.as_ref()[2], d.as_ref()[3]]);
    format!("{:06}", n % 1_000_000)
}

/// What the app sends before it learns the PC's number: binds its own.
pub fn commitment(nonce: &[u8], app_cert: &[u8], pc_cert: &[u8]) -> String {
    hex(digest(&SHA256, &[nonce, app_cert, pc_cert].concat()).as_ref())
}

/// No CA vouches for the app: any certificate is taken here, and the user
/// compares the code. The handshake's signature is checked all the same.
#[derive(Debug)]
struct AnyCertificate(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(&self, _end: &CertificateDer<'_>, _intermediates: &[CertificateDer<'_>], _name: &ServerName<'_>,
                          _ocsp: &[u8], _now: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, _message: &[u8], _cert: &CertificateDer<'_>, _dss: &DigitallySignedStruct)
                              -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct)
                              -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

struct Wire<S: Read + Write> {
    stream: S,
}

impl<S: Read + Write> Wire<S> {
    fn send(&mut self, header: Value) -> std::io::Result<()> {
        let data = header.to_string().into_bytes();
        let mut message = (data.len() as u32).to_be_bytes().to_vec();
        message.extend_from_slice(&data);
        self.stream.write_all(&message)?;
        self.stream.flush()
    }

    fn receive(&mut self, limit: usize) -> Result<Value, String> {
        let mut length = [0u8; 4];
        self.stream.read_exact(&mut length).map_err(|e| format!("the tablet closed the connection ({e})"))?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > limit {
            return Err(format!("bad header length {length}"));
        }
        let mut data = vec![0u8; length];
        self.stream.read_exact(&mut data).map_err(|e| e.to_string())?;
        let header: Value = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
        if !header.is_object() {
            return Err("a message that is not an object".into());
        }
        Ok(header)
    }
}

/// Pairs with the app at address; ask(name, code) shows the code and says
/// whether the user confirmed it. (fingerprint, name) of the tablet.
pub fn pair(address: SocketAddr, ask: impl FnOnce(&str, &str) -> bool) -> Result<(String, String), String> {
    let (cert_path, key_path) = config::identity_files()?;
    let ours = CertificateDer::from_pem_file(&cert_path).map_err(|e| e.to_string())?;
    let key = PrivateKeyDer::from_pem_file(&key_path).map_err(|e| e.to_string())?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13]).map_err(|e| e.to_string())?
        .dangerous().with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_client_auth_cert(vec![ours.clone()], key).map_err(|e| e.to_string())?;
    let tcp = TcpStream::connect_timeout(&address, Duration::from_secs(5)).map_err(|e| format!("{address}: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(20))).ok();
    tcp.set_nodelay(true).ok();
    let name = ServerName::try_from("plusone.invalid").unwrap();
    let connection = rustls::ClientConnection::new(Arc::new(tls), name).map_err(|e| e.to_string())?;
    let mut wire = Wire { stream: rustls::StreamOwned::new(connection, tcp) };

    wire.send(json!({"type": "hello", "name": config::hostname(), "version": PROTOCOL, "paired": false, "pair": true}))
        .map_err(|e| format!("TLS with the tablet: {e}"))?;
    let theirs = wire.stream.conn.peer_certificates().and_then(|c| c.first()).map(|c| c.to_vec())
        .ok_or("the tablet showed no certificate")?;
    let fingerprint = plusone_link::fingerprint(&theirs);
    let hello = wire.receive(UNPAIRED_HEADER)?;
    if hello["pairing"] == "closed" {
        return Err("the tablet's pairing window is shut: open Plus One on the tablet, then \"Pair a new PC\"".into());
    }
    let tablet: String = hello["name"].as_str().unwrap_or("tablet").chars().take(config::MAX_NAME).collect();
    if hello["version"].as_u64() != Some(PROTOCOL) {
        return Err(format!("{tablet} speaks version {}, this PC {PROTOCOL}: update Plus One's app", hello["version"]));
    }
    // The app commits to its number, learns ours, then shows its own.
    let commit = wire.receive(UNPAIRED_HEADER)?;
    let mut nonce = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce).map_err(|_| "no random number")?;
    wire.send(json!({"type": "pair-nonce", "nonce": hex(&nonce)})).map_err(|e| e.to_string())?;
    let reveal = wire.receive(UNPAIRED_HEADER)?;
    let their_nonce = reveal["nonce"].as_str().and_then(unhex).unwrap_or_default();
    if commit["type"] != "pair-commit" || their_nonce.len() != 16
        || commit["commit"].as_str() != Some(commitment(&their_nonce, &theirs, &ours).as_str()) {
        return Err(format!("{tablet} refused the pairing (its commitment does not hold)"));
    }
    let code = pairing_code(&ours, &theirs, &nonce, &their_nonce);
    wire.stream.sock.set_read_timeout(Some(Duration::from_secs(130))).ok();
    let accepted = ask(&tablet, &code);
    wire.send(json!({"type": if accepted { "pair-ok" } else { "pair-no" }})).map_err(|e| e.to_string())?;
    let answer = wire.receive(UNPAIRED_HEADER)?;
    if !accepted || answer["type"] != "pair-ok" {
        return Err(format!("pairing with {tablet} refused"));
    }
    config::add_paired(&fingerprint, &tablet)?;
    let _ = wire.send(json!({"type": "bye"}));
    Ok((fingerprint, tablet))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_does_not_depend_on_the_certificates_order() {
        let (a, b) = (b"first certificate".to_vec(), b"second".to_vec());
        assert_eq!(pairing_code(&a, &b, b"pc", b"app"), pairing_code(&b, &a, b"pc", b"app"));
        assert_eq!(pairing_code(&a, &b, b"pc", b"app").len(), 6);
    }

    #[test]
    fn the_code_is_trust_py_s() {
        // python: trust.pairing_code(b"a", b"b", b"c", b"d") -> sha256(b"abcd")[:4] % 1e6
        let d = digest(&SHA256, b"abcd");
        let n = u32::from_be_bytes(d.as_ref()[..4].try_into().unwrap()) % 1_000_000;
        assert_eq!(pairing_code(b"a", b"b", b"c", b"d"), format!("{n:06}"));
    }
}
