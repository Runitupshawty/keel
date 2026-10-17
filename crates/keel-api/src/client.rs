//! A JSON-RPC client of `keel-daemon` over its local socket.

use crate::error::{ApiError, Result};
use crate::socket::{self, Closable, Conn};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::time::Duration;

/// How long `connect` waits for a busy daemon.
pub const CONNECT_WAIT: Duration = Duration::from_secs(3);
/// Default per-request timeout.
pub const REQUEST_WAIT: Duration = Duration::from_secs(120);
/// The timeout of `library.backup` and `library.restore` (and of their `execute`): they
/// copy whole databases within the request, not as a job.
pub const LONG_REQUEST_WAIT: Duration = Duration::from_secs(6 * 60 * 60);

/// How long a request for `operation` may take (for `execute`, the plan's operation).
pub fn request_wait(operation: &str) -> Duration {
    match operation {
        "library.backup" | "library.restore" => LONG_REQUEST_WAIT,
        _ => REQUEST_WAIT,
    }
}
/// Longest answer read.
const MAX_RESPONSE: u64 = 256 * 1024 * 1024;

pub struct Client {
    conn: Option<BufReader<Box<dyn Conn>>>,
    next: u64,
    pub timeout: Duration,
    /// Notifications that arrived while waiting for answers (after `subscribe`).
    pub notifications: Vec<Value>,
    /// Set for a closable connection: a timeout closes it, so the reader thread ends.
    closer: Option<Arc<Closable>>,
}

/// A [`Closable`] connection as a [`Conn`] the client owns.
struct Shared(Arc<Closable>);

impl Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

impl Client {
    /// Connects to the daemon listening on `name` (`HostConfig::socket_name`).
    pub fn connect(name: &str) -> io::Result<Client> {
        let (conn, _) = socket::connect(name, CONNECT_WAIT)?;
        Ok(Self::over(conn))
    }

    /// As [`Client::connect`] over a closable connection: when a request or a wait for a
    /// notification times out, the connection is closed, so the thread reading it ends
    /// instead of staying blocked on a stalled daemon.
    pub fn connect_closable(name: &str) -> io::Result<Client> {
        Ok(Self::over_closable(socket::connect_closable(
            name,
            CONNECT_WAIT,
        )?))
    }

    pub fn over(conn: Box<dyn Conn>) -> Client {
        Client {
            conn: Some(BufReader::new(conn)),
            next: 1,
            timeout: REQUEST_WAIT,
            notifications: Vec::new(),
            closer: None,
        }
    }

    pub fn over_closable(conn: Arc<Closable>) -> Client {
        Client {
            closer: Some(conn.clone()),
            ..Self::over(Box::new(Shared(conn)))
        }
    }

    /// A timed-out read still runs on its thread: closing the connection ends it.
    fn timed_out(&self, message: &str) -> io::Error {
        if let Some(c) = &self.closer {
            c.close();
        }
        io::Error::new(io::ErrorKind::TimedOut, message.to_owned())
    }

    /// Sends `line` (a newline is added) and reads lines until `done` accepts one, within
    /// `timeout`; other lines are kept as notifications. A timeout drops the connection.
    fn exchange(
        &mut self,
        line: Vec<u8>,
        done: impl Fn(&Value) -> bool + Send + 'static,
    ) -> io::Result<Value> {
        let mut conn = self
            .conn
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "connection lost"))?;
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let result = (|| -> io::Result<(Value, Vec<Value>)> {
                let w = conn.get_mut();
                w.write_all(&line)?;
                w.write_all(b"\n")?;
                w.flush()?;
                let mut notes = Vec::new();
                loop {
                    let mut buf = Vec::new();
                    (&mut conn).take(MAX_RESPONSE).read_until(b'\n', &mut buf)?;
                    if !buf.ends_with(b"\n") {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the daemon closed the connection",
                        ));
                    }
                    let v: Value = serde_json::from_slice(&buf)?;
                    if done(&v) {
                        return Ok((v, notes));
                    }
                    notes.push(v);
                }
            })();
            let _ = tx.send((conn, result));
        });
        match rx.recv_timeout(self.timeout) {
            Ok((conn, result)) => {
                self.conn = Some(conn);
                let (v, notes) = result?;
                self.notifications.extend(notes);
                Ok(v)
            }
            Err(_) => Err(self.timed_out("the daemon did not answer in time")),
        }
    }

    /// Sends a raw message and returns the answer with the same `id` (tests, tools).
    pub fn raw(&mut self, line: Vec<u8>, id: Value) -> io::Result<Value> {
        self.exchange(line, move |v| v.get("id") == Some(&id))
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let line = serde_json::to_vec(&req).map_err(|e| ApiError::failed(e.to_string()))?;
        let answer = self.raw(line, json!(id)).map_err(|e| {
            let code = match e.kind() {
                io::ErrorKind::TimedOut => ApiError::TIMEOUT,
                _ => ApiError::FAILED,
            };
            ApiError::new(code, format!("keel-daemon: {e}"))
        })?;
        if let Some(err) = answer.get("error") {
            return Err(serde_json::from_value(err.clone())
                .unwrap_or_else(|_| ApiError::failed(err.to_string())));
        }
        Ok(answer.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Waits up to `wait` for the next notification (a timeout drops the connection).
    pub fn next_notification(&mut self, wait: Duration) -> io::Result<Value> {
        if !self.notifications.is_empty() {
            return Ok(self.notifications.remove(0));
        }
        let mut conn = self
            .conn
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "connection lost"))?;
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let r = (&mut conn).take(MAX_RESPONSE).read_until(b'\n', &mut buf);
            let _ = tx.send((conn, r.map(|_| buf)));
        });
        let (conn, buf) = rx
            .recv_timeout(wait)
            .map_err(|_| self.timed_out("no notification"))?;
        self.conn = Some(conn);
        Ok(serde_json::from_slice(&buf?)?)
    }
}

impl crate::Backend for Client {
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        Client::call(self, method, params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interprocess::local_socket::prelude::*;

    #[test]
    fn a_timeout_closes_a_closable_connection() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = socket::name(
            "keel-test-client",
            &format!("{}-{nanos}", std::process::id()),
        );
        let listener = socket::bind(&name).unwrap();
        let (tx, rx) = crossbeam_channel::bounded(1);
        // A stalled daemon: reads the request, never answers, reports when the client hangs up.
        std::thread::spawn(move || {
            let conn = listener.accept().unwrap();
            let mut conn = BufReader::new(conn);
            let mut line = String::new();
            conn.read_line(&mut line).unwrap();
            let mut rest = Vec::new();
            let _ = tx.send(conn.read_to_end(&mut rest).map(|_| rest.len()));
        });
        let mut client = Client::connect_closable(&name).unwrap();
        client.timeout = Duration::from_millis(200);
        let err = client.call("system.search", json!({})).unwrap_err();
        assert_eq!(err.code, ApiError::TIMEOUT);
        let hung_up = rx.recv_timeout(Duration::from_secs(10));
        socket::remove_stale(&name);
        assert_eq!(hung_up.expect("the connection was closed").unwrap(), 0);
    }
}
