//! Runs aria2c in RPC mode and talks to it over JSON-RPC.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Aria2 {
    child: Child,
    url: String,
    token: String,
    agent: ureq::Agent,
}

/// What the UI needs to know about one download.
#[derive(Clone, Debug)]
pub struct Download {
    pub gid: String,
    pub status: String,
    pub name: String,
    pub dir: String,
    pub uris: Vec<String>,
    pub total: u64,
    pub done: u64,
    pub speed: u64,
    pub error_code: Option<u32>,
    pub error_message: String,
}

const KEYS: &[&str] = &[
    "gid",
    "status",
    "totalLength",
    "completedLength",
    "downloadSpeed",
    "errorCode",
    "errorMessage",
    "files",
    "dir",
];

impl Aria2 {
    pub fn spawn(dir: &Path, session: &Path) -> Result<Self> {
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let token = format!("{:x}{:x}", nanos, std::process::id());

        let mut cmd = Command::new("aria2c");
        cmd.args([
            "--enable-rpc=true",
            "--rpc-listen-all=false",
            &format!("--rpc-listen-port={port}"),
            &format!("--rpc-secret={token}"),
            &format!("--dir={}", dir.display()),
            &format!("--save-session={}", session.display()),
            "--save-session-interval=5",
            "--continue=true", // resume partial downloads
            "--max-tries=0",   // aria2's own retries: unlimited
            "--retry-wait=5",
            "--timeout=30",
            "--connect-timeout=15",
            "--lowest-speed-limit=1K", // treat a stalled connection as an error and reconnect
            "--max-connection-per-server=8",
            "--split=8",
            "--min-split-size=5M",
            "--max-concurrent-downloads=5",
            "--file-allocation=none",
            "--auto-file-renaming=false", // never write "file.1.rar"; reuse the partial file
            "--allow-overwrite=false",
            "--content-disposition-default-utf8=true",
            "--summary-interval=0",
            "--console-log-level=error",
            "--quiet=true",
        ]);
        if session.exists() {
            cmd.arg(format!("--input-file={}", session.display()));
        }
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start aria2c — is it installed?")?;

        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        let mut aria = Aria2 {
            child,
            url: format!("http://127.0.0.1:{port}/jsonrpc"),
            token,
            agent,
        };

        let start = Instant::now();
        loop {
            if aria.call("aria2.getVersion", vec![]).is_ok() {
                return Ok(aria);
            }
            if let Some(status) = aria.child.try_wait()? {
                bail!("aria2c exited during startup ({status})");
            }
            if start.elapsed() > Duration::from_secs(10) {
                bail!("aria2c did not answer on its RPC port");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn call(&self, method: &str, params: Vec<Value>) -> Result<Value> {
        let mut all = vec![json!(format!("token:{}", self.token))];
        all.extend(params);
        let body = json!({"jsonrpc": "2.0", "id": "dl", "method": method, "params": all});
        let mut resp = self
            .agent
            .post(&self.url)
            .config()
            .http_status_as_error(false)
            .build()
            .send_json(&body)?;
        let reply: Value = resp.body_mut().read_json()?;
        if let Some(err) = reply.get("error") {
            bail!("{}", err["message"].as_str().unwrap_or("aria2 error"));
        }
        Ok(reply["result"].clone())
    }

    pub fn add(&self, uris: &[String], dir: Option<&str>, out: Option<&str>) -> Result<String> {
        let mut opts = serde_json::Map::new();
        if let Some(d) = dir {
            opts.insert("dir".into(), json!(d));
        }
        if let Some(o) = out {
            opts.insert("out".into(), json!(o));
        }
        let gid = self.call("aria2.addUri", vec![json!(uris), Value::Object(opts)])?;
        Ok(gid.as_str().unwrap_or_default().to_string())
    }

    /// Caps the combined speed of all downloads, in bytes per second. 0 means no cap.
    pub fn set_limit(&self, bytes_per_sec: u64) -> Result<()> {
        let opts = json!({"max-overall-download-limit": bytes_per_sec.to_string()});
        self.call("aria2.changeGlobalOption", vec![opts]).map(drop)
    }

    pub fn pause(&self, gid: &str) -> Result<()> {
        self.call("aria2.pause", vec![json!(gid)]).map(drop)
    }

    pub fn unpause(&self, gid: &str) -> Result<()> {
        self.call("aria2.unpause", vec![json!(gid)]).map(drop)
    }

    /// Stops a running or waiting download and forgets it.
    pub fn remove(&self, gid: &str) -> Result<()> {
        let _ = self.call("aria2.remove", vec![json!(gid)]);
        // The stop is async; give aria2 a moment before dropping the result.
        for _ in 0..20 {
            if self
                .call("aria2.removeDownloadResult", vec![json!(gid)])
                .is_ok()
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    pub fn forget(&self, gid: &str) -> Result<()> {
        self.call("aria2.removeDownloadResult", vec![json!(gid)])
            .map(drop)
    }

    pub fn list(&self) -> Result<Vec<Download>> {
        let keys = json!(KEYS);
        let mut out = Vec::new();
        for (method, params) in [
            ("aria2.tellActive", vec![keys.clone()]),
            (
                "aria2.tellWaiting",
                vec![json!(0), json!(1000), keys.clone()],
            ),
            (
                "aria2.tellStopped",
                vec![json!(0), json!(1000), keys.clone()],
            ),
        ] {
            if let Value::Array(items) = self.call(method, params)? {
                out.extend(items.iter().map(parse));
            }
        }
        Ok(out)
    }

    /// Asks aria2 to save its session and exit, so unfinished downloads resume next time.
    pub fn shutdown(&mut self) {
        let _ = self.call("aria2.saveSession", vec![]);
        let _ = self.call("aria2.forceShutdown", vec![]);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            if !self.is_alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Aria2 {
    fn drop(&mut self) {
        if self.is_alive() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn num(v: &Value) -> u64 {
    v.as_str().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn parse(v: &Value) -> Download {
    let file = &v["files"][0];
    let path = file["path"].as_str().unwrap_or_default();
    let uris: Vec<String> = file["uris"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|u| u["uri"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut unique = uris.clone();
    unique.dedup();
    let name = if !path.is_empty() {
        Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        unique
            .first()
            .map(|u| {
                u.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(u)
                    .to_string()
            })
            .unwrap_or_default()
    };
    Download {
        gid: v["gid"].as_str().unwrap_or_default().into(),
        status: v["status"].as_str().unwrap_or_default().into(),
        name,
        dir: v["dir"].as_str().unwrap_or_default().into(),
        uris: unique,
        total: num(&v["totalLength"]),
        done: num(&v["completedLength"]),
        speed: num(&v["downloadSpeed"]),
        error_code: v["errorCode"].as_str().and_then(|s| s.parse().ok()),
        error_message: v["errorMessage"].as_str().unwrap_or_default().into(),
    }
}
