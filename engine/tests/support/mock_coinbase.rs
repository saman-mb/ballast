#![allow(dead_code)]

//! Local mock Coinbase Advanced REST server and independent ES256 JWT
//! verifier for adapter tests.
//!
//! Binds an ephemeral loopback port, records every request, and returns the
//! fixture response chosen by the test closure. No test touches a live venue.
//! The fixture keys are placeholder test keys generated only for this tree.

use base64::Engine as _;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePrivateKey;
use p256::SecretKey;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Placeholder CDP API key id used by fixtures.
pub const KEY_NAME: &str = "organizations/placeholder-org/apiKeys/placeholder-key";

/// Deterministic placeholder SEC1 EC private key PEM derived from a fixed
/// scalar (never a real key; the tree stores no literal PEM key material).
#[must_use]
pub fn fixture_key_pem() -> String {
    pem_from_scalar([0x11_u8; 32])
}

/// Second placeholder SEC1 EC private key PEM for mismatched-signature tests.
#[must_use]
pub fn wrong_fixture_key_pem() -> String {
    pem_from_scalar([0x22_u8; 32])
}

/// Same placeholder key with literal `\n` escapes, matching one-line env use.
#[must_use]
pub fn fixture_key_pem_escaped() -> String {
    fixture_key_pem().replace('\n', "\\n")
}

/// A short body marker from a fixture PEM, used in redaction assertions.
#[must_use]
pub fn key_body_marker(key_pem: &str) -> String {
    key_pem
        .lines()
        .nth(1)
        .unwrap_or_default()
        .chars()
        .take(16)
        .collect()
}

fn pem_from_scalar(scalar: [u8; 32]) -> String {
    let secret = SecretKey::from_slice(&scalar).expect("fixture scalar is valid for p256");
    use p256::pkcs8::LineEnding;
    secret
        .to_sec1_pem(LineEnding::LF)
        .expect("fixture key encodes as sec1 pem")
        .to_string()
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl RecordedRequest {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    #[must_use]
    pub fn bearer_token(&self) -> Option<&str> {
        self.header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
    }
}

type Handler = Arc<dyn Fn(&RecordedRequest) -> (u16, String) + Send + Sync>;

pub struct MockCoinbaseHttpServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockCoinbaseHttpServer {
    pub fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock coinbase server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let addr = listener.local_addr().expect("listener addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_server = Arc::clone(&requests);
        let stop_server = Arc::clone(&stop);
        let handler: Handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_server.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        if let Some(request) = read_request(&stream) {
                            requests_server
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(request.clone());
                            let (status, body) = handler(&request);
                            let _ = write_response(stream, status, &body);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        });
        Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    #[must_use]
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[must_use]
    pub fn requests_with_prefix(&self, prefix: &str) -> Vec<RecordedRequest> {
        self.requests()
            .into_iter()
            .filter(|request| request.path.starts_with(prefix))
            .collect()
    }
}

impl Drop for MockCoinbaseHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<RecordedRequest> {
    let mut stream = stream.try_clone().ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut data = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                data.extend_from_slice(&buffer[..count]);
                let text = String::from_utf8_lossy(&data);
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let content_length = text[..header_end]
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            if key.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    if data.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&data).to_string();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Some(RecordedRequest {
        method,
        path,
        headers,
        body: body.to_owned(),
    })
}

fn write_response(mut stream: TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = if status == 200 { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

/// Decoded JWT segments for independent verification.
#[derive(Debug, Clone)]
pub struct DecodedJwt {
    pub header: Value,
    pub claims: Value,
    pub signing_input: String,
    pub signature: Vec<u8>,
}

#[must_use]
pub fn decode_coinbase_jwt(token: &str) -> Option<DecodedJwt> {
    let mut parts = token.split('.');
    let header_b64 = parts.next()?;
    let claims_b64 = parts.next()?;
    let signature_b64 = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header: Value = serde_json::from_slice(&engine.decode(header_b64).ok()?).ok()?;
    let claims: Value = serde_json::from_slice(&engine.decode(claims_b64).ok()?).ok()?;
    let signature = engine.decode(signature_b64).ok()?;
    Some(DecodedJwt {
        header,
        claims,
        signing_input: format!("{header_b64}.{claims_b64}"),
        signature,
    })
}

fn verifying_key(key_pem: &str) -> Result<VerifyingKey, String> {
    let secret = SecretKey::from_sec1_pem(key_pem)
        .or_else(|_| SecretKey::from_pkcs8_pem(key_pem))
        .map_err(|_| "fixture key parse failed".to_owned())?;
    let point = secret.public_key().to_sec1_bytes();
    VerifyingKey::from_sec1_bytes(&point).map_err(|_| "fixture verifying key failed".to_owned())
}

/// Independently verify a Coinbase CDP ES256 JWT: header alg/kid/typ/nonce,
/// claims sub/iss/nbf/exp/ttl, optional `uri` binding, optional wall-clock
/// window, and the P-256 ECDSA signature.
pub fn verify_coinbase_jwt(
    key_id: &str,
    key_pem: &str,
    token: &str,
    expected_uri: Option<&str>,
    now_unix: Option<i64>,
) -> Result<DecodedJwt, String> {
    let decoded = decode_coinbase_jwt(token).ok_or_else(|| "jwt decode failed".to_owned())?;
    let header = decoded
        .header
        .as_object()
        .ok_or_else(|| "jwt header is not an object".to_owned())?;
    if header.get("alg").and_then(Value::as_str) != Some("ES256") {
        return Err("jwt alg is not ES256".to_owned());
    }
    if header.get("typ").and_then(Value::as_str) != Some("JWT") {
        return Err("jwt typ is not JWT".to_owned());
    }
    if header.get("kid").and_then(Value::as_str) != Some(key_id) {
        return Err("jwt kid mismatch".to_owned());
    }
    let nonce = header
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if nonce.is_empty() {
        return Err("jwt nonce missing".to_owned());
    }
    let claims = decoded
        .claims
        .as_object()
        .ok_or_else(|| "jwt claims is not an object".to_owned())?;
    if claims.get("sub").and_then(Value::as_str) != Some(key_id) {
        return Err("jwt sub mismatch".to_owned());
    }
    if claims.get("iss").and_then(Value::as_str) != Some("cdp") {
        return Err("jwt iss mismatch".to_owned());
    }
    let nbf = claims
        .get("nbf")
        .and_then(Value::as_i64)
        .ok_or_else(|| "jwt nbf missing".to_owned())?;
    let exp = claims
        .get("exp")
        .and_then(Value::as_i64)
        .ok_or_else(|| "jwt exp missing".to_owned())?;
    if exp <= nbf || exp - nbf > 120 {
        return Err("jwt exp window invalid".to_owned());
    }
    match expected_uri {
        Some(uri) => {
            if claims.get("uri").and_then(Value::as_str) != Some(uri) {
                return Err("jwt uri mismatch".to_owned());
            }
        }
        None => {
            if claims.contains_key("uri") {
                return Err("websocket jwt must not carry uri".to_owned());
            }
        }
    }
    if let Some(now) = now_unix {
        if now < nbf || now >= exp {
            return Err("jwt outside validity window".to_owned());
        }
    }
    if decoded.signature.len() != 64 {
        return Err("jwt signature length invalid".to_owned());
    }
    let signature = Signature::from_slice(&decoded.signature)
        .map_err(|_| "jwt signature parse failed".to_owned())?;
    let verifying = verifying_key(key_pem)?;
    verifying
        .verify(decoded.signing_input.as_bytes(), &signature)
        .map_err(|_| "jwt signature invalid".to_owned())?;
    Ok(decoded)
}

/// Verify the Authorization bearer header of a recorded REST request against
/// its method and path (including query string).
pub fn verify_coinbase_rest_request(
    key_id: &str,
    key_pem: &str,
    request: &RecordedRequest,
    now_unix: Option<i64>,
) -> bool {
    let Some(token) = request.bearer_token() else {
        return false;
    };
    let expected_uri = format!("{} api.coinbase.com{}", request.method, request.path);
    verify_coinbase_jwt(key_id, key_pem, token, Some(&expected_uri), now_unix).is_ok()
}
