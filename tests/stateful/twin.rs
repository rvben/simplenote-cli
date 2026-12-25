//! A Simperium and Simplenote login fake that keeps what it is sent.
//!
//! It is an HTTPS intercepting proxy, so the real binary runs with its real
//! endpoints and nothing leaves the machine.
//!
//! From the Simperium HTTP reference (simperium.com/docs/reference/http):
//! object GET with and without `/v/{n}`, `X-Simperium-Version`, POST merging
//! the sent fields into the object unless `replace=1`, `response=1`, 404 for a
//! version that does not exist, 412 for an empty change, and the index's
//! `limit`, `mark` and `data` parameters.
//!
//! From the repository's fixtures, not the reference: index entries shaped as
//! `{id, v, d}` and the login request and response.
//!
//! Unverified: a POST against an older existing version is applied field by
//! field to the latest object (the service transforms changes, and how it
//! merges overlapping content is not modelled); index order and the form of
//! `mark` are invented; the page size is capped below `limit` to force paging;
//! a repeated `ccid` is not deduplicated because no test sends one.

use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};

pub const TOKEN: &str = "fixture-token";
const PAGE_CAP: usize = 2;
const BUCKET: &str = "/1/chalk-bump-f49/note/";

#[derive(Default)]
pub struct Store {
    /// Creation order; each note keeps every version, oldest first.
    notes: Vec<(String, Vec<Value>)>,
    /// Requests the fake does not understand. Any entry fails the test.
    pub violations: Vec<String>,
    /// A change made by another client right after the next read of a note.
    race: Option<(String, Value)>,
}

impl Store {
    fn versions(&self, id: &str) -> Option<&Vec<Value>> {
        self.notes.iter().find(|(i, _)| i == id).map(|(_, v)| v)
    }
    pub fn current(&self, id: &str) -> Value {
        self.versions(id)
            .expect("note exists")
            .last()
            .unwrap()
            .clone()
    }
    pub fn version(&self, id: &str) -> u64 {
        self.versions(id).expect("note exists").len() as u64
    }
    pub fn write(&mut self, id: &str, record: Value) {
        match self.notes.iter_mut().find(|(i, _)| i == id) {
            Some((_, versions)) => versions.push(record),
            None => self.notes.push((id.into(), vec![record])),
        }
    }
    #[cfg(unix)]
    pub fn race_after_next_read(&mut self, id: &str, patch: Value) {
        self.race = Some((id.into(), patch));
    }
    pub fn snapshot(&self) -> Vec<(String, Vec<Value>)> {
        self.notes.clone()
    }
}

struct Reply {
    status: u16,
    version: Option<u64>,
    body: String,
}
fn status(status: u16) -> Reply {
    Reply {
        status,
        version: None,
        body: String::new(),
    }
}
fn ok(version: Option<u64>, body: &Value) -> Reply {
    Reply {
        status: 200,
        version,
        body: body.to_string(),
    }
}

pub struct Twin {
    pub store: Arc<Mutex<Store>>,
    pub proxy: String,
    pub ca: tempfile::NamedTempFile,
}

impl Twin {
    pub fn start() -> Self {
        let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
            "api.simperium.com".into(),
            "app.simplenote.com".into(),
        ])
        .unwrap();
        let mut ca = tempfile::NamedTempFile::new().unwrap();
        ca.write_all(cert.pem().as_bytes()).unwrap();
        let tls = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let store = Arc::new(Mutex::new(Store::default()));
        let shared = store.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (tls, store) = (tls.clone(), shared.clone());
                thread::spawn(move || serve(stream, tls, &store));
            }
        });
        Self { store, proxy, ca }
    }
}

fn head(stream: &mut impl Read) -> Option<String> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).ok()?;
        bytes.push(byte[0]);
    }
    String::from_utf8(bytes).ok()
}
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn serve(mut stream: TcpStream, tls: Arc<rustls::ServerConfig>, store: &Mutex<Store>) {
    let Some(connect) = head(&mut stream) else {
        return;
    };
    let host = ["api.simperium.com", "app.simplenote.com"]
        .into_iter()
        .find(|host| connect.starts_with(&format!("CONNECT {host}:443 ")));
    let Some(host) = host else {
        store.lock().unwrap().violations.push(connect);
        return;
    };
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .unwrap();
    let connection = rustls::ServerConnection::new(tls).unwrap();
    let mut stream = rustls::StreamOwned::new(connection, stream);
    let Some(request) = head(&mut stream) else {
        return;
    };
    let length = header(&request, "content-length").map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).unwrap();
    let mut first = request.split_whitespace();
    let (method, target) = (first.next().unwrap(), first.next().unwrap());
    let reply = {
        let mut store = store.lock().unwrap();
        route(&mut store, host, method, target, &request, &body).unwrap_or_else(|| {
            store.violations.push(format!("{method} {host}{target}"));
            status(400)
        })
    };
    let version = reply
        .version
        .map_or(String::new(), |v| format!("X-Simperium-Version: {v}\r\n"));
    let _ = write!(
        stream,
        "HTTP/1.1 {} Fixture\r\nContent-Type: application/json\r\n{version}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    let _ = stream.flush();
}

/// `None` means the request is outside what this fake models.
fn route(
    store: &mut Store,
    host: &str,
    method: &str,
    target: &str,
    request: &str,
    body: &[u8],
) -> Option<Reply> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query: Vec<(&str, &str)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect();
    let param = |name: &str| query.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
    if host == "app.simplenote.com" {
        let sent: Value = serde_json::from_slice(body).ok()?;
        return (method == "POST"
            && path == "/account/complete-login"
            && sent == json!({"username": "test@example.com", "auth_code": "ABC123"}))
        .then(|| ok(None, &json!({"sync_token": TOKEN})));
    }
    if header(request, "x-simperium-token") != Some(TOKEN) {
        return Some(status(401));
    }
    let parts: Vec<&str> = path.strip_prefix(BUCKET)?.split('/').collect();
    match (method, parts.as_slice()) {
        ("GET", ["index"]) => {
            if query
                .iter()
                .any(|(k, _)| !["data", "limit", "mark"].contains(k))
                || param("data") != Some("true")
            {
                return None;
            }
            let limit: usize = param("limit")?.parse().ok()?;
            let start: usize = match param("mark") {
                Some(mark) => mark.strip_prefix("mark-")?.parse().ok()?,
                None => 0,
            };
            let end = (start + limit.min(PAGE_CAP)).min(store.notes.len());
            let entries: Vec<Value> = store.notes[start..end]
                .iter()
                .map(|(id, v)| json!({"id": id, "v": v.len(), "d": v.last()}))
                .collect();
            let mut page = json!({"index": entries});
            if end < store.notes.len() {
                page["mark"] = json!(format!("mark-{end}"));
            }
            Some(ok(None, &page))
        }
        ("GET", ["i", id]) | ("GET", ["i", id, "v", _]) if query.is_empty() => {
            let Some(versions) = store.versions(id) else {
                return Some(status(404));
            };
            let number = match parts.get(3) {
                Some(n) => n.parse().ok()?,
                None => versions.len(),
            };
            let Some(record) = number.checked_sub(1).and_then(|i| versions.get(i)) else {
                return Some(status(404));
            };
            let reply = ok(Some(number as u64), record);
            if store.race.as_ref().is_some_and(|(raced, _)| raced == id) {
                let (_, patch) = store.race.take().unwrap();
                let mut record = store.current(id);
                merge(&mut record, &patch);
                store.write(id, record);
            }
            Some(reply)
        }
        ("POST", ["i", id]) | ("POST", ["i", id, "v", _]) => {
            if query
                .iter()
                .any(|(k, _)| !["response", "ccid", "replace"].contains(k))
            {
                return None;
            }
            let patch: Value = serde_json::from_slice(body).ok()?;
            patch.as_object()?;
            let versions = store.versions(id);
            if let Some(number) = parts.get(3) {
                let number: usize = number.parse().ok()?;
                if number == 0 || number > versions.map_or(0, Vec::len) {
                    return Some(status(404));
                }
            }
            let latest = versions.and_then(|v| v.last()).cloned();
            let mut record = latest.clone().unwrap_or_else(|| json!({}));
            if param("replace") == Some("1") {
                record = patch.clone();
            } else {
                merge(&mut record, &patch);
            }
            if latest.as_ref() == Some(&record) {
                return Some(status(412));
            }
            store.write(id, record.clone());
            let version = Some(store.version(id));
            Some(if param("response") == Some("1") {
                ok(version, &record)
            } else {
                Reply {
                    status: 200,
                    version,
                    body: String::new(),
                }
            })
        }
        _ => None,
    }
}

fn merge(record: &mut Value, patch: &Value) {
    for (key, value) in patch.as_object().unwrap() {
        record[key] = value.clone();
    }
}
