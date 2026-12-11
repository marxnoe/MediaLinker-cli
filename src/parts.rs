//! Uploads in parts, for files bigger than one request may carry: Cloudflare, in front of
//! medialinker.noecore.com, turns away requests over 100 MB. A server that takes parts says so
//! with `partMb` in `/config` (its `src/parts.rs` has the protocol):
//!
//! 1. `POST /parts` with what the upload becomes (`upload`, `share` or `public`), its name and size;
//! 2. `PUT /parts/{id}?offset=N` for each part, where `offset` is how much has arrived;
//! 3. the usual `POST /upload`, `/share` or `/public`, with a `parts` field instead of `file`.
//!
//! An encrypted upload is the same ciphertext stream as in one go, sent a part at a time.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Seek, Write},
    path::PathBuf,
    sync::Mutex,
    thread,
    time::Duration,
};

use serde::Deserialize;
use serde_json::json;
use ureq::{Agent, http::Response};

use crate::{Result, check, net_err};

/// The parts `ml` sends: well under the 100 MB a proxy may let through, and quick to send again.
pub const PART_BYTES: u64 = 32 * 1024 * 1024;
/// Seconds to wait before each retry of a part that didn't make it: about two minutes in all,
/// enough for a server to restart for an update.
const RETRY_WAITS: [u64; 8] = [1, 2, 4, 8, 15, 30, 30, 30];

/// The upload under way, as (server, ID), so Ctrl+C can cancel it on the server.
static CURRENT: Mutex<Option<(String, String)>> = Mutex::new(None);

/// An agent that gives up on a connection that stalls, so a part can be tried again.
pub fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .user_agent(concat!("ml/", env!("CARGO_PKG_VERSION")))
        .tls_config(crate::clip::net::tls_config())
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_per_write(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(120)))
        .build()
        .into()
}

/// The biggest part `ml` should send to `server`, or `None` if the server takes no parts (older
/// servers) or can't say.
pub fn part_bytes(agent: &Agent, server: &str) -> Option<u64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Config {
        part_mb: Option<u64>,
    }
    let mut res = agent.get(format!("{server}/config")).call().ok()?;
    if !res.status().is_success() {
        return None;
    }
    let mb = res.body_mut().read_json::<Config>().ok()?.part_mb?;
    (mb > 0).then(|| PART_BYTES.min(mb * 1024 * 1024))
}

/// An upload in parts on the server. Unless it's [`finished`](Upload::finished), dropping it
/// cancels it there, so a failed or abandoned upload doesn't hold on to disk space.
pub struct Upload<'a> {
    agent: &'a Agent,
    server: &'a str,
    pub id: String,
    size: u64,
    done: bool,
}

impl<'a> Upload<'a> {
    /// Starts an upload of `size` bytes that will become a `to` (`upload`, `share` or `public`).
    pub fn start(agent: &'a Agent, server: &'a str, to: &str, name: &str, size: u64) -> Result<Self> {
        #[derive(Deserialize)]
        struct Started {
            id: String,
        }
        let res = agent
            .post(format!("{server}/parts"))
            .send_json(json!({ "to": to, "name": name, "size": size }))
            .map_err(net_err(server))?;
        let started: Started = check(res)?
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer from server: {e}"))?;
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some((server.to_string(), started.id.clone()));
        // Best effort: if something else watches Ctrl+C already, the upload just waits out its hour.
        let _ = ctrlc::set_handler(|| {
            if let Some((server, id)) = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).take() {
                eprintln!();
                cancel(&self::agent(), &server, &id);
            }
            std::process::exit(130);
        });
        Ok(Self {
            agent,
            server,
            id: started.id,
            size,
            done: false,
        })
    }

    /// Sends all of `body`, `part` bytes at a time, showing progress on a terminal.
    pub fn send(&self, body: &mut dyn Read, part: u64) -> Result<()> {
        let progress = io::stderr().is_terminal();
        let mut buf = vec![0; part as usize];
        let mut at = 0u64;
        loop {
            let n = fill(body, &mut buf).map_err(|e| format!("cannot read the file: {e}"))?;
            if n == 0 {
                break;
            }
            self.put(at, &buf[..n])?;
            at += n as u64;
            if progress {
                eprint!("\rUploading… {}%", at * 100 / self.size.max(1));
            }
        }
        if progress {
            eprint!("\r{:20}\r", "");
        }
        if at != self.size {
            return Err("the file changed while it was uploading".into());
        }
        Ok(())
    }

    /// Puts one part at `at`, trying again from wherever the server says it got to when it doesn't
    /// make it.
    fn put(&self, at: u64, part: &[u8]) -> Result<()> {
        #[derive(Deserialize)]
        struct Arrived {
            received: u64,
            #[serde(default)]
            busy: bool,
        }
        let end = at + part.len() as u64;
        let mut received = at;
        let mut failures = 0;
        while received < end {
            let url = format!("{}/parts/{}?offset={received}", self.server, self.id);
            let sent = self
                .agent
                .put(&url)
                .header("Content-Type", "application/octet-stream")
                .send(&part[(received - at) as usize..]);
            let mut wait = true;
            let error = match sent {
                Ok(mut res) if res.status().is_success() => match res.body_mut().read_json::<Arrived>() {
                    Ok(a) => {
                        received = a.received;
                        failures = 0;
                        continue;
                    }
                    Err(e) => format!("unexpected answer from server: {e}"),
                },
                // The server has a different idea of how much arrived (a part made it but its
                // answer didn't), or an earlier try is still arriving: carry on from there.
                Ok(mut res) if res.status() == 409 => match res.body_mut().read_json::<Arrived>() {
                    Ok(a) => {
                        received = a.received;
                        wait = a.busy;
                        "the server is still receiving an earlier try".into()
                    }
                    Err(e) => format!("unexpected answer from server: {e}"),
                },
                Ok(res) if retryable(&res) => format!("server answered {}", res.status()),
                Ok(res) => return check(res).map(|_| ()),
                Err(e) => net_err(self.server)(e),
            };
            if failures == RETRY_WAITS.len() {
                return Err(error);
            }
            if wait {
                thread::sleep(Duration::from_secs(RETRY_WAITS[failures]));
            }
            failures += 1;
            if received < at || received > end {
                return Err("the upload got out of step with the server; try again".into());
            }
        }
        Ok(())
    }

    /// The server took the upload: nothing to cancel any more.
    pub fn finished(mut self) {
        self.done = true;
    }
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if !self.done {
            cancel(self.agent, self.server, &self.id);
        }
    }
}

fn cancel(agent: &Agent, server: &str, id: &str) {
    let _ = agent.delete(format!("{server}/parts/{id}")).call();
}

/// Failures that may well go away: the server or a proxy not answering, or too busy.
fn retryable(res: &Response<ureq::Body>) -> bool {
    let s = res.status().as_u16();
    s == 408 || s == 429 || s >= 500
}

/// Reads until `buf` is full or the source ends; returns how much it got.
fn fill(source: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match source.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// Finds out how big piped input is, which an upload in parts must say up front: what fits in
/// `limit` stays in memory, anything bigger goes to a temporary file that is deleted afterwards.
pub fn spool(mut source: Box<dyn Read>, limit: u64) -> Result<(Box<dyn Read>, u64)> {
    let mut head = Vec::new();
    (&mut source)
        .take(limit + 1)
        .read_to_end(&mut head)
        .map_err(|e| format!("cannot read stdin: {e}"))?;
    if head.len() as u64 <= limit {
        let size = head.len() as u64;
        return Ok((Box::new(io::Cursor::new(head)), size));
    }
    let mut temp = TempFile::new().map_err(|e| format!("cannot make a temporary file for stdin: {e}"))?;
    let copied = (|| {
        temp.file.write_all(&head)?;
        io::copy(&mut source, &mut temp.file)?;
        temp.file.flush()?;
        temp.file.rewind()?;
        temp.file.metadata().map(|m| m.len())
    })()
    .map_err(|e| format!("cannot keep stdin in {}: {e}", temp.path.display()))?;
    Ok((Box::new(temp), copied))
}

/// A file in the temp folder, deleted when dropped.
struct TempFile {
    file: File,
    path: PathBuf,
}

impl TempFile {
    fn new() -> io::Result<Self> {
        let path = env::temp_dir().join(format!("ml-upload-{:016x}.tmp", crate::rand_u64()));
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
        Ok(Self { file, path })
    }
}

impl Read for TempFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_input_stays_in_memory_and_big_input_goes_to_a_file() {
        let (mut r, size) = spool(Box::new(io::Cursor::new(vec![7u8; 10])), 10).unwrap();
        assert_eq!(size, 10);
        let mut back = Vec::new();
        r.read_to_end(&mut back).unwrap();
        assert_eq!(back, vec![7u8; 10]);

        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let (mut r, size) = spool(Box::new(io::Cursor::new(data.clone())), 10).unwrap();
        assert_eq!(size, 1000);
        let mut back = Vec::new();
        r.read_to_end(&mut back).unwrap();
        assert_eq!(back, data);
    }
}
