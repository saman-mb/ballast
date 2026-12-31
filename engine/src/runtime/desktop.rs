//! Opt-in local IPC for a single managed paper engine. The unprivileged
//! health listener has no controls. Neither service accepts a database path
//! or arbitrary network destination from a request.
mod snapshot;

use super::{accounts::db, cli_halt, cli_set_autonomy, cli_set_strategy, load_autonomy_enabled};
use crate::ledger::PaperLedger;
use crate::observability::{handle_candles_query, HealthState};
use ballast_protocol::{
    decode, encode, Command, Operation, Payload, Request, Response, Session, MAX_REQUEST,
    MAX_RESPONSE, REQUEST, RESPONSE, SESSION_FILE, VERSION,
};

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use uuid::Uuid;

pub(super) struct Bridge {
    descriptor: PathBuf,
    task: JoinHandle<()>,
    _lock: File,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.descriptor);
    }
}

struct Service {
    session: Session,
    path: PathBuf,
    health: HealthState,
    shutdown: watch::Sender<bool>,
    revision: Mutex<Revision>,
}

#[derive(Default)]
struct Revision {
    current: u64,
    // Changes made through the existing CLI must also invalidate old controls.
    controls: Option<(i64, String, String, bool)>,
}

impl Revision {
    fn observe(&mut self, ledger: &PaperLedger, path: &Path) -> Result<(), String> {
        let controls = ledger
            .conn
            .query_row(
                "SELECT coalesce(max(rowid),0),
             coalesce((SELECT strategy_id FROM paper_accounts WHERE account_id='strategy_a'),''),
             coalesce((SELECT strategy_id FROM paper_accounts WHERE account_id='strategy_b'),'')
             FROM kill_switch_events",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        load_autonomy_enabled(path),
                    ))
                },
            )
            .map_err(db)?;
        if self.controls.as_ref().is_some_and(|prev| prev != &controls) {
            self.current += 1;
        }
        self.controls = Some(controls);
        Ok(())
    }

    fn accept(&mut self, expected: u64) -> Result<(), String> {
        if expected != self.current {
            return Err("stale desktop revision, refresh required".into());
        }
        // Consume the revision before invoking a control, including failed attempts.
        self.current += 1;
        Ok(())
    }
}

fn validate(session: &Session, request: &Request) -> Result<(), String> {
    if request.version != VERSION
        || request.session_id != session.session_id
        || Uuid::parse_str(&request.nonce).is_err()
    {
        return Err("stale desktop session".into());
    }
    Ok(())
}

impl Service {
    fn dispatch(&self, op: Operation) -> Result<(u64, Payload), String> {
        let mut revision = self.revision.lock().map_err(|_| "desktop unavailable")?;
        if self.shutdown.is_closed() || *self.shutdown.borrow() {
            return Err("paper engine stopping".into());
        }
        let ledger = PaperLedger::open_read_only(&self.path).map_err(db)?;
        revision.observe(&ledger, &self.path)?;
        let result = match op {
            Operation::Snapshot => {
                Payload::Snapshot(Box::new(snapshot::read(self, &ledger, revision.current)?))
            }
            Operation::Control {
                expected_revision,
                command,
            } => {
                revision.accept(expected_revision)?;
                let message = match command {
                    Command::Halt { reason } => {
                        cli_halt(&self.path, reason.trim())?;
                        "Paper kill switch engaged".to_owned()
                    }
                    // The CLI requires the exclusive ledger lease. This service
                    // exists only while the running engine owns that lease.
                    Command::Clear { .. } => {
                        return Err("stop the paper engine before an audited clear".into())
                    }
                    Command::SetStrategy { account, strategy } => {
                        cli_set_strategy(&self.path, &account, &strategy)?
                    }
                    Command::SetAutonomy { enabled } => cli_set_autonomy(&self.path, enabled)?,
                    Command::Shutdown => "Paper engine stopping".to_owned(),
                };
                revision.observe(&ledger, &self.path)?;
                Payload::Ack(message)
            }
            Operation::Candles { .. } => unreachable!("async candle request"),
        };
        Ok((revision.current, result))
    }

    async fn candles(&self, symbol: &str, interval: &str) -> Result<(u64, Payload), String> {
        if !symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'/')
            || !interval.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err("invalid candle request".into());
        }
        let path = format!("/candles?symbol={symbol}&interval={interval}");
        let (status, body) = handle_candles_query(&self.health, &path).await;
        if status != "200 OK" {
            return Err("invalid or unavailable candle series".into());
        }
        let data = serde_json::from_str(&body).map_err(db)?;
        Ok((
            self.revision
                .lock()
                .map_err(|_| "desktop unavailable")?
                .current,
            Payload::Candles(data),
        ))
    }

    async fn serve(self: Arc<Self>, mut stream: TcpStream) -> Result<(), String> {
        let key = self.session.secret.as_bytes();
        let len = stream.read_u32().await.map_err(db)? as usize;
        if len > MAX_REQUEST {
            return Err("oversize desktop request".into());
        }
        let mut frame = vec![0; len];
        stream.read_exact(&mut frame).await.map_err(db)?;
        let request: Request = decode(key, REQUEST, &frame)?;
        validate(&self.session, &request)?;
        let shutdown = matches!(
            request.operation,
            Operation::Control {
                command: Command::Shutdown,
                ..
            }
        );
        let response = match request.operation {
            Operation::Candles { symbol, interval } => self.candles(&symbol, &interval).await,
            op => {
                let service = Arc::clone(&self);
                tokio::task::spawn_blocking(move || service.dispatch(op))
                    .await
                    .map_err(db)?
            }
        };
        let (revision, result) = match response {
            Ok((revision, data)) => (revision, Ok(data)),
            Err(error) => (0, Err(error)),
        };
        let stop = shutdown && result.is_ok();
        let reply = Response {
            version: VERSION,
            session_id: self.session.session_id.clone(),
            nonce: request.nonce,
            revision,
            result,
        };
        let frame = encode(key, RESPONSE, &reply)?;
        if frame.len() > MAX_RESPONSE {
            return Err("oversize desktop response".into());
        }
        stream.write_u32(frame.len() as u32).await.map_err(db)?;
        stream.write_all(&frame).await.map_err(db)?;
        if stop {
            let _ = self.shutdown.send(true);
        }
        Ok(())
    }
}

pub(super) async fn start(
    dir: &Path,
    path: &Path,
    health: HealthState,
    shutdown: watch::Sender<bool>,
) -> Result<Bridge, String> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder.create(dir).map_err(db)?;
        let metadata = dir.symlink_metadata().map_err(db)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o022 != 0 {
            return Err("desktop session directory must be private".into());
        }
    }
    #[cfg(not(unix))]
    builder.create(dir).map_err(db)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("session.lock"))
        .map_err(db)?;
    lock.try_lock()
        .map_err(|_| "desktop session already running")?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(db)?;
    let session = Session {
        version: VERSION,
        session_id: Uuid::new_v4().to_string(),
        secret: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
        port: listener.local_addr().map_err(db)?.port(),
    };
    let descriptor = dir.join(SESSION_FILE);
    let temp = dir.join(format!("{}.tmp", session.session_id));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(db)?;
    if let Err(e) = file
        .write_all(&serde_json::to_vec(&session).map_err(db)?)
        .and_then(|()| fs::rename(&temp, &descriptor))
    {
        let _ = fs::remove_file(&temp);
        return Err(db(e));
    }
    let service = Arc::new(Service {
        session,
        path: path.to_owned(),
        health,
        shutdown,
        revision: Mutex::default(),
    });
    let task = tokio::spawn(async move {
        let mut peers = JoinSet::new();
        loop {
            tokio::select! {
                _ = peers.join_next(), if !peers.is_empty() => {}
                incoming = listener.accept(), if peers.len() < 16 => {
                    let Ok((stream,_)) = incoming else { break };
                    let instance = Arc::clone(&service);
                    peers.spawn(async move {
                        let _ = timeout(Duration::from_secs(10),instance.serve(stream)).await;
                    });
                }
            }
        }
    });
    Ok(Bridge {
        descriptor,
        task,
        _lock: lock,
    })
}

#[cfg(test)]
mod tests;
