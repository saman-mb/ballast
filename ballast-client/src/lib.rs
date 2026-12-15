//! Blocking desktop IPC. Use from a worker thread. No ledger or broker access.
#![forbid(unsafe_code)]
pub use ballast_protocol::Command;
use ballast_protocol::{
    decode, encode, Operation, Payload, Request, Response, Session, MAX_REQUEST, MAX_RESPONSE,
    REQUEST, RESPONSE, SESSION_FILE, VERSION,
};
use serde_json::Value;
use std::{
    fs::File,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

/// A client is pinned to one engine instance. Reattach explicitly on restart.
pub struct Client {
    session: Session,
    revision: Option<u64>,
}

impl Client {
    pub fn attach(dir: &Path) -> Result<Self, String> {
        let path = dir.join(SESSION_FILE);
        let metadata = path.symlink_metadata().map_err(|_| "no desktop session")?;
        if !metadata.is_file() || metadata.len() > MAX_REQUEST as u64 {
            return Err("invalid desktop session descriptor".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err("desktop session descriptor is not private".into());
            }
        }
        let file = File::open(path).map_err(|_| "cannot open desktop session")?;
        let session = serde_json::from_reader(file.take(MAX_REQUEST as u64))
            .map_err(|_| "invalid desktop session descriptor")?;
        let mut client = Self::from_session(session)?;
        client.snapshot()?;
        Ok(client)
    }

    fn from_session(session: Session) -> Result<Self, String> {
        if session.version != VERSION
            || session.port == 0
            || session.session_id.is_empty()
            || session.secret.len() != 64
            || !session.secret.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err("invalid or incompatible desktop session".into());
        }
        Ok(Self {
            session,
            revision: None,
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session.session_id
    }

    fn verify(&self, nonce: &str, reply: &Response) -> Result<(), String> {
        if reply.version != VERSION || reply.session_id != self.session_id() || reply.nonce != nonce
        {
            return Err("stale or incompatible desktop reply".into());
        }
        Ok(())
    }

    fn call(&self, operation: Operation) -> Result<Response, String> {
        let request = Request {
            version: VERSION,
            session_id: self.session_id().to_owned(),
            nonce: Uuid::new_v4().to_string(),
            operation,
        };
        let key = self.session.secret.as_bytes();
        let bytes = encode(key, REQUEST, &request)?;
        if bytes.len() > MAX_REQUEST {
            return Err("desktop request too large".into());
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.session.port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))
            .map_err(|_| "desktop engine unavailable")?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .map_err(|e| e.to_string())?;
        stream
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .and_then(|()| stream.write_all(&bytes))
            .map_err(|e| e.to_string())?;
        let mut len = [0; 4];
        stream.read_exact(&mut len).map_err(|e| e.to_string())?;
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_RESPONSE {
            return Err("desktop response too large".into());
        }
        let mut buf = vec![0; len];
        stream.read_exact(&mut buf).map_err(|e| e.to_string())?;
        let reply = decode(key, RESPONSE, &buf)?;
        self.verify(&request.nonce, &reply)?;
        Ok(reply)
    }

    pub fn snapshot(&mut self) -> Result<Value, String> {
        self.revision = None;
        let reply = self.call(Operation::Snapshot)?;
        let Payload::Snapshot(snapshot) = reply.result? else {
            return Err("expected desktop snapshot".into());
        };
        if snapshot.session_id != self.session_id() || snapshot.revision != reply.revision {
            return Err("inconsistent desktop snapshot".into());
        }
        self.revision = Some(reply.revision);
        serde_json::to_value(snapshot).map_err(|e| e.to_string())
    }

    pub fn candles(&self, symbol: &str, interval: &str) -> Result<Value, String> {
        let reply = self.call(Operation::Candles {
            symbol: symbol.into(),
            interval: interval.into(),
        })?;
        let Payload::Candles(series) = reply.result? else {
            return Err("expected candle series".into());
        };
        if series.symbol != symbol || series.interval != interval {
            return Err("mismatched candle series".into());
        }
        serde_json::to_value(series).map_err(|e| e.to_string())
    }

    /// Never retry automatically when delivery is uncertain.
    pub fn command(&mut self, command: Command) -> Result<String, String> {
        let expected_revision = self
            .revision
            .take()
            .ok_or("refresh before sending a command")?;
        let reply = self.call(Operation::Control {
            expected_revision,
            command,
        })?;
        let Payload::Ack(message) = reply.result? else {
            return Err("invalid command acknowledgement".into());
        };
        self.revision = Some(reply.revision);
        Ok(message)
    }
}

#[cfg(test)]
mod tests;
