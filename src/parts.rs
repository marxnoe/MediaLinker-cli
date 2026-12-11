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
    io::{self, Read, Seek, Write},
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
/// Piped input kept in a temporary file, so Ctrl+C can delete it.
static TEMP: Mutex<Option<PathBuf>> = Mutex::new(None);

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

/// What a server that takes uploads in parts allows.
#[derive(Clone, Copy)]
pub struct Limits {
    /// The biggest part `ml` sends there.
    pub part: u64,
    /// The biggest file it takes, in MB.
    pub max_mb: u64,
}

/// What `server` allows, or `None` if it takes no parts (older servers) or can't say.
pub fn limits(agent: &Agent, server: &str) -> Option<Limits> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Config {
        part_mb: Option<u64>,
        max_mb: u64,
    }
    let mut res = agent.get(format!("{server}/config")).call().ok()?;
    if !res.status().is_success() {
        return None;
    }
    let config = res.body_mut().read_json::<Config>().ok()?;
    let mb = config.part_mb.filter(|&mb| mb > 0)?;
    Some(Limits {
        part: PART_BYTES.min(mb * 1024 * 1024),
        max_mb: config.max_mb,
    })
}

/// From here on, Ctrl+C (or SIGTERM, or a closed terminal) cancels the upload on the server and
/// deletes a temporary file, then `ml` ends just as it did before anything watched for it: killed
/// by that same signal, so the shell prints its new line and a script running `ml` stops too.
/// Signals `ml` was started ignoring (`nohup`, `&` in a script) stay ignored, and a second Ctrl+C
/// during the clean-up ends `ml` at once. Best effort: if the signals can't be watched, an upload
/// waits out its hour on the server.
#[cfg(unix)]
pub fn watch_ctrl_c() {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let watched: Vec<_> = [SIGINT, SIGTERM, SIGHUP].into_iter().filter(|&s| !ignored(s)).collect();
    let Ok(mut signals) = signal_hook::iterator::Signals::new(&watched) else {
        return;
    };
    thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            for &s in &watched {
                // SAFETY: plain libc call with constant arguments, putting back the default action.
                unsafe { libc::signal(s, libc::SIG_DFL) };
            }
            clean_up();
            // SAFETY: as above; the default action of each watched signal ends the process.
            unsafe { libc::raise(signal) };
            std::process::exit(128 + signal);
        }
    });
}

/// Whether `ml` was started with `signal` ignored, as `nohup` does with SIGHUP.
#[cfg(unix)]
fn ignored(signal: libc::c_int) -> bool {
    // SAFETY: reads the current action into a zeroed struct and changes nothing (no new action).
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0 && current.sa_sigaction == libc::SIG_IGN
    }
}

/// Windows: as on Unix, ending with STATUS_CONTROL_C_EXIT, as Windows ends a process on Ctrl+C.
#[cfg(windows)]
pub fn watch_ctrl_c() {
    let _ = ctrlc::set_handler(|| {
        clean_up();
        std::process::exit(0xC000_013Au32 as i32);
    });
}

/// Cancels the upload under way and deletes the temporary file, if there are any.
fn clean_up() {
    if let Some((server, id)) = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).take() {
        cancel(&agent(), &server, &id);
    }
    if let Some(path) = TEMP.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = fs::remove_file(path);
    }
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
    pub fn start(agent: &'a Agent, server: &'a str, to: &str, name: &str, size: u64, encrypted: bool) -> Result<Self> {
        #[derive(Deserialize)]
        struct Started {
            id: String,
        }
        let res = agent
            .post(format!("{server}/parts"))
            .send_json(json!({ "to": to, "name": name, "size": size, "encrypted": encrypted }))
            .map_err(net_err(server))?;
        let started: Started = check(res)?
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer from server: {e}"))?;
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some((server.to_string(), started.id.clone()));
        Ok(Self {
            agent,
            server,
            id: started.id,
            size,
            done: false,
        })
    }

    /// Sends all of `body`, `part` bytes at a time, quietly, as an upload in one request does.
    pub fn send(&self, body: &mut dyn Read, part: u64) -> Result<()> {
        let mut buf = vec![0; part as usize];
        let mut at = 0u64;
        loop {
            let n = fill(body, &mut buf).map_err(|e| format!("cannot read the file: {e}"))?;
            if n == 0 {
                break;
            }
            self.put(at, &buf[..n])?;
            at += n as u64;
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
            // How much the server says arrived, from a 409, and whether a try is still arriving.
            let mut there = None;
            let error = match sent {
                Ok(mut res) if res.status().is_success() => match res.body_mut().read_json::<Arrived>() {
                    Ok(a) if a.received > received && a.received <= end => {
                        received = a.received;
                        failures = 0;
                        continue;
                    }
                    // Taken, but nothing arrived (a proxy lost the body): try again, not for ever.
                    Ok(a) if a.received == received => "the server got none of the part".into(),
                    Ok(_) => return Err("the upload got out of step with the server; try again".into()),
                    Err(e) => format!("unexpected answer from server: {e}"),
                },
                // The server has a different idea of how much arrived (a part made it but its
                // answer didn't), or an earlier try is still arriving: carry on from there.
                Ok(mut res) if res.status() == 409 => match res.body_mut().read_json::<Arrived>() {
                    Ok(a) => {
                        there = Some(a.busy);
                        received = a.received;
                        if a.busy {
                            "the server is still receiving an earlier try".into()
                        } else {
                            "the upload got out of step with the server".into()
                        }
                    }
                    Err(e) => format!("unexpected answer from server: {e}"),
                },
                Ok(res) if retryable(&res) => format!("server answered {}", res.status()),
                Ok(res) => return check(res).map(|_| ()),
                Err(e) => net_err(self.server)(e),
            };
            if received < at || received > end {
                return Err("the upload got out of step with the server; try again".into());
            }
            if received == end {
                break;
            }
            if failures == RETRY_WAITS.len() {
                return Err(error);
            }
            // No need to wait after hearing where to carry on from, unless a try is still arriving.
            if there != Some(false) {
                thread::sleep(Duration::from_secs(RETRY_WAITS[failures]));
            }
            failures += 1;
        }
        if received != end {
            return Err("the upload got out of step with the server; try again".into());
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

/// Deletes an upload on the server, giving up after two seconds so neither an error nor Ctrl+C
/// waits on it: the server deletes it within the hour anyway.
fn cancel(agent: &Agent, server: &str, id: &str) {
    let _ = agent
        .delete(format!("{server}/parts/{id}"))
        .config()
        .timeout_global(Some(Duration::from_secs(2)))
        .build()
        .call();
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
/// More than `max_mb` is refused as soon as it's clear, rather than after filling the disk.
pub fn spool(mut source: Box<dyn Read>, limit: u64, max_mb: u64) -> Result<(Box<dyn Read>, u64)> {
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
    let max = max_mb * 1024 * 1024;
    let copied = (|| {
        temp.file.write_all(&head)?;
        io::copy(&mut (&mut source).take(max + 1), &mut temp.file)?;
        temp.file.flush()?;
        temp.file.rewind()?;
        temp.file.metadata().map(|m| m.len())
    })()
    .map_err(|e| format!("cannot keep stdin in {}: {e}", temp.path.display()))?;
    if copied > max {
        // What the server says about a file that's too big.
        return Err(format!("File exceeds {max_mb} MB limit"));
    }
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
        *TEMP.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.clone());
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
        *TEMP.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piped_input_is_kept_in_memory_or_a_temporary_file_up_to_the_limit() {
        let (mut r, size) = spool(Box::new(io::Cursor::new(vec![7u8; 10])), 10, 1).unwrap();
        assert_eq!(size, 10);
        let mut back = Vec::new();
        r.read_to_end(&mut back).unwrap();
        assert_eq!(back, vec![7u8; 10]);

        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let (mut r, size) = spool(Box::new(io::Cursor::new(data.clone())), 10, 1).unwrap();
        assert_eq!(size, 1000);
        let mut back = Vec::new();
        r.read_to_end(&mut back).unwrap();
        assert_eq!(back, data);
        let path = TEMP.lock().unwrap().clone().unwrap();
        assert!(path.exists());
        drop(r);
        assert!(!path.exists(), "the temporary file goes with it");

        // Too much is refused and leaves nothing behind. (One test: `TEMP` is shared.)
        let big = io::repeat(1).take(1024 * 1024 + 1);
        let err = spool(Box::new(big), 10, 1).err().unwrap();
        assert_eq!(err, "File exceeds 1 MB limit");
        assert!(TEMP.lock().unwrap().is_none());
    }
}
