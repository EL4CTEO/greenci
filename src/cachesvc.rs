//! A local stand-in for GitHub's cache service.
//!
//! Actions built on `@actions/cache` (`Swatinem/rust-cache`, `setup-node`
//! with `cache:`, ...) do not touch the disk themselves: they ask a service
//! named by `ACTIONS_CACHE_URL` to store and return archives. Without one
//! they skip caching and every run starts cold. This is that service,
//! speaking the same REST protocol, backed by a folder.

use std::collections::hash_map::RandomState;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::util;

const WORKERS_PER_LISTENER: usize = 4;

/// A cache service shared by the container jobs of a run.
pub struct CacheService {
    pub port: u16,
    /// A second listener containers can reach, when there is one.
    pub docker: Option<(IpAddr, u16)>,
    /// Sent back by actions as `Authorization: Bearer`; anything without it
    /// is refused.
    pub token: String,
    listeners: Vec<Arc<Server>>,
}

impl Drop for CacheService {
    fn drop(&mut self) {
        for listener in &self.listeners {
            for _ in 0..WORKERS_PER_LISTENER {
                listener.unblock();
            }
        }
    }
}

impl CacheService {
    /// The value of `ACTIONS_CACHE_URL` for a step running on this machine.
    pub fn host_url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// The same for a step in a container, or `None` if containers cannot
    /// reach the service here.
    pub fn container_url(&self) -> Option<String> {
        match self.docker {
            Some((ip, port)) => Some(format!("http://{ip}:{port}/")),
            // Docker Desktop routes this name to the host's loopback.
            None if cfg!(any(windows, target_os = "macos")) => {
                Some(format!("http://host.docker.internal:{}/", self.port))
            }
            None => None,
        }
    }
}

fn random_token() -> String {
    // RandomState is seeded by the OS; two of them make a 128-bit token.
    let word = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", word(), word())
}

/// Starts the service on the loopback interface, and on `docker_ip` too
/// when given (the Docker bridge on Linux).
pub fn start(dir: PathBuf, docker_ip: Option<IpAddr>) -> Result<CacheService> {
    fs::create_dir_all(&dir)?;
    let state = Arc::new(State { dir, token: random_token(), next: AtomicU64::new(util::now_ms()) });
    let mut listeners = Vec::new();
    let mut listen = |address: String| -> Result<u16> {
        let server =
            Arc::new(Server::http(&address).map_err(|e| anyhow!("cache service on {address}: {e}"))?);
        let port = server.server_addr().to_ip().map_or(0, |a| a.port());
        for _ in 0..WORKERS_PER_LISTENER {
            let (server, state) = (server.clone(), state.clone());
            thread::spawn(move || {
                while let Ok(request) = server.recv() {
                    state.handle(request);
                }
            });
        }
        listeners.push(server);
        Ok(port)
    };
    let port = listen("127.0.0.1:0".to_string())?;
    let docker = docker_ip.and_then(|ip| listen(format!("{ip}:0")).ok().map(|port| (ip, port)));
    Ok(CacheService { port, docker, token: state.token.clone(), listeners })
}

struct State {
    dir: PathBuf,
    token: String,
    next: AtomicU64,
}

fn json_response(status: u16, body: &Value) -> Response<io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "application/json").expect("a valid header");
    Response::from_string(body.to_string()).with_status_code(status).with_header(header)
}

fn header<'r>(request: &'r Request, name: &'static str) -> Option<&'r str> {
    request.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(url: &str, name: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| percent_decode(value))
    })
}

impl State {
    fn meta_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn data_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.bin"))
    }

    fn part_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.part"))
    }

    fn entries(&self) -> Vec<(u64, Value)> {
        let mut entries: Vec<(u64, Value)> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let id: u64 = path.file_stem()?.to_str()?.parse().ok()?;
                (path.extension()? == "json").then_some(())?;
                let meta: Value = serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()?;
                Some((id, meta))
            })
            .collect();
        // Newest first.
        entries.sort_by_key(|(_, meta)| std::cmp::Reverse(meta["created"].as_u64().unwrap_or(0)));
        entries
    }

    /// The best committed entry for `keys`: the first key that matches
    /// exactly, or else as a prefix, among entries of the same version.
    fn find(&self, keys: &[String], version: &str) -> Option<(u64, Value)> {
        let entries: Vec<(u64, Value)> = self
            .entries()
            .into_iter()
            .filter(|(_, m)| m["committed"] == true && m["version"] == version)
            .collect();
        keys.iter().find_map(|key| {
            entries
                .iter()
                .find(|(_, m)| m["key"].as_str() == Some(key))
                .or_else(|| {
                    entries
                        .iter()
                        .find(|(_, m)| m["key"].as_str().is_some_and(|k| k.starts_with(key.as_str())))
                })
                .cloned()
        })
    }

    fn handle(&self, mut request: Request) {
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or("").trim_start_matches('/').to_string();
        let segments: Vec<&str> = path.split('/').collect();
        let method = request.method().clone();
        let response = match (&method, segments.as_slice()) {
            (Method::Get, ["download", id]) => {
                if query(&url, "token").as_deref() != Some(self.token.as_str()) {
                    json_response(401, &json!({"message": "bad token"})).boxed()
                } else {
                    match id.parse().ok().and_then(|id| File::open(self.data_path(id)).ok()) {
                        Some(file) => Response::from_file(file).boxed(),
                        None => json_response(404, &json!({"message": "no such cache"})).boxed(),
                    }
                }
            }
            (_, ["_apis", "artifactcache", rest @ ..]) => {
                let authorized = header(&request, "Authorization")
                    .is_some_and(|value| value.strip_prefix("Bearer ").unwrap_or(value) == self.token);
                if authorized {
                    let host = header(&request, "Host").unwrap_or("127.0.0.1").to_string();
                    self.api(&mut request, &method, rest, &url, &host).unwrap_or_else(|error| {
                        json_response(500, &json!({"message": error.to_string()})).boxed()
                    })
                } else {
                    json_response(401, &json!({"message": "missing or wrong token"})).boxed()
                }
            }
            _ => json_response(404, &json!({"message": "not found"})).boxed(),
        };
        let _ = request.respond(response);
    }

    fn api(
        &self,
        request: &mut Request,
        method: &Method,
        rest: &[&str],
        url: &str,
        host: &str,
    ) -> Result<tiny_http::ResponseBox> {
        let read_json = |request: &mut Request| -> Result<Value> {
            let mut body = String::new();
            request.as_reader().take(1 << 20).read_to_string(&mut body)?;
            Ok(serde_json::from_str(&body)?)
        };
        Ok(match (method, rest) {
            // Look up a cache.
            (Method::Get, ["cache"]) => {
                let keys: Vec<String> =
                    query(url, "keys").unwrap_or_default().split(',').map(str::to_string).collect();
                let version = query(url, "version").unwrap_or_default();
                match self.find(&keys, &version) {
                    Some((id, meta)) => json_response(
                        200,
                        &json!({
                            "result": "hit",
                            "cacheKey": meta["key"],
                            "cacheVersion": meta["version"],
                            "scope": "refs/heads/main",
                            "creationTime": util::iso8601(meta["created"].as_u64().unwrap_or(0) / 1000),
                            "archiveLocation": format!("http://{host}/download/{id}?token={}", self.token),
                        }),
                    )
                    .boxed(),
                    None => Response::empty(204).boxed(),
                }
            }
            // Listing, only used by actions for debug output.
            (Method::Get, ["caches"]) => {
                json_response(200, &json!({"totalCount": 0, "artifactCaches": []})).boxed()
            }
            // Reserve an entry to upload into.
            (Method::Post, ["caches"]) => {
                let body = read_json(request)?;
                let (key, version) =
                    (body["key"].as_str().unwrap_or(""), body["version"].as_str().unwrap_or(""));
                if key.is_empty() {
                    return Ok(json_response(400, &json!({"message": "key is required"})).boxed());
                }
                let exists = self
                    .entries()
                    .iter()
                    .any(|(_, m)| m["committed"] == true && m["key"] == key && m["version"] == version);
                if exists {
                    return Ok(json_response(409, &json!({"message": "cache already exists"})).boxed());
                }
                let id = self.next.fetch_add(1, Ordering::SeqCst);
                let meta =
                    json!({"key": key, "version": version, "created": util::now_ms(), "committed": false});
                util::write_atomic(&self.meta_path(id), meta.to_string().as_bytes())?;
                File::create(self.part_path(id))?;
                json_response(201, &json!({"cacheId": id})).boxed()
            }
            // Upload one chunk. Chunks arrive in any order, several at once.
            (Method::Patch, ["caches", id]) => {
                let id: u64 = id.parse()?;
                let start = header(request, "Content-Range")
                    .and_then(|range| range.strip_prefix("bytes "))
                    .and_then(|range| range.split('-').next())
                    .and_then(|start| start.trim().parse::<u64>().ok())
                    .ok_or_else(|| anyhow!("a chunk needs a Content-Range"))?;
                let mut file = OpenOptions::new().write(true).open(self.part_path(id))?;
                file.seek(SeekFrom::Start(start))?;
                io::copy(request.as_reader(), &mut file)?;
                Response::empty(204).boxed()
            }
            // Commit: the upload is complete.
            (Method::Post, ["caches", id]) => {
                let id: u64 = id.parse()?;
                let expected = read_json(request)?["size"].as_u64();
                let actual = fs::metadata(self.part_path(id))?.len();
                if expected.is_some_and(|size| size != actual) {
                    return Ok(json_response(
                        400,
                        &json!({"message": format!("expected {} bytes, received {actual}", expected.unwrap_or(0))}),
                    )
                    .boxed());
                }
                fs::rename(self.part_path(id), self.data_path(id))?;
                let mut meta: Value = serde_json::from_str(&fs::read_to_string(self.meta_path(id))?)?;
                meta["committed"] = json!(true);
                meta["size"] = json!(actual);
                util::write_atomic(&self.meta_path(id), meta.to_string().as_bytes())?;
                Response::empty(204).boxed()
            }
            _ => json_response(404, &json!({"message": "not found"})).boxed(),
        })
    }
}

/// Removes uploads that were never committed, left by interrupted runs.
pub fn sweep(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "part") {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(path.with_extension("json"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;

    /// A minimal HTTP client: enough to check the service by itself.
    fn http(port: u16, method: &str, path: &str, headers: &[(&str, String)], body: &[u8]) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let status = String::from_utf8_lossy(&raw[..split]).split(' ').nth(1).unwrap().parse().unwrap();
        (status, raw[split + 4..].to_vec())
    }

    #[test]
    fn decoding() {
        assert_eq!(percent_decode("a%2Cb%20c+d%"), "a,b c d%");
        assert_eq!(query("/x?keys=k1%2Ck2&version=v", "keys").as_deref(), Some("k1,k2"));
        assert_eq!(query("/x?keys=k1", "version"), None);
    }

    #[test]
    fn reserve_upload_commit_find_download() {
        let dir = tempfile::tempdir().unwrap();
        let service = start(dir.path().to_path_buf(), None).unwrap();
        let auth = [("Authorization", format!("Bearer {}", service.token))];
        let api = "/_apis/artifactcache";

        // Nothing yet, and nothing without the token.
        assert_eq!(
            http(service.port, "GET", &format!("{api}/cache?keys=deps-1&version=v1"), &auth, b"").0,
            204
        );
        assert_eq!(
            http(service.port, "GET", &format!("{api}/cache?keys=deps-1&version=v1"), &[], b"").0,
            401
        );

        let (status, body) = http(
            service.port,
            "POST",
            &format!("{api}/caches"),
            &auth,
            br#"{"key":"deps-1","version":"v1"}"#,
        );
        assert_eq!(status, 201);
        let id = serde_json::from_slice::<Value>(&body).unwrap()["cacheId"].as_u64().unwrap();

        // Two chunks, the second one first.
        let chunk = |range: &str, data: &[u8]| {
            let mut headers = auth.to_vec();
            headers.push(("Content-Range", range.to_string()));
            http(service.port, "PATCH", &format!("{api}/caches/{id}"), &headers, data).0
        };
        assert_eq!(chunk("bytes 5-9/*", b"WORLD"), 204);
        assert_eq!(chunk("bytes 0-4/*", b"hello"), 204);

        // Not visible until committed, and the size must be right.
        assert_eq!(
            http(service.port, "GET", &format!("{api}/cache?keys=deps-1&version=v1"), &auth, b"").0,
            204
        );
        assert_eq!(
            http(service.port, "POST", &format!("{api}/caches/{id}"), &auth, br#"{"size":99}"#).0,
            400
        );
        assert_eq!(
            http(service.port, "POST", &format!("{api}/caches/{id}"), &auth, br#"{"size":10}"#).0,
            204
        );

        // Exact key, prefix key, wrong version.
        let (status, body) =
            http(service.port, "GET", &format!("{api}/cache?keys=deps-1&version=v1"), &auth, b"");
        assert_eq!(status, 200);
        let hit: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(hit["cacheKey"], "deps-1");
        let (status, body) =
            http(service.port, "GET", &format!("{api}/cache?keys=other%2Cdeps-&version=v1"), &auth, b"");
        assert_eq!(
            (status, serde_json::from_slice::<Value>(&body).unwrap()["cacheKey"].clone()),
            (200, json!("deps-1"))
        );
        assert_eq!(
            http(service.port, "GET", &format!("{api}/cache?keys=deps-1&version=v2"), &auth, b"").0,
            204
        );

        // The archive comes back whole, and only with the token.
        let location = hit["archiveLocation"].as_str().unwrap();
        let path = &location[location.find("/download").unwrap()..];
        assert_eq!(http(service.port, "GET", path, &[], b""), (200, b"helloWORLD".to_vec()));
        assert_eq!(http(service.port, "GET", &format!("/download/{id}?token=nope"), &[], b"").0, 401);

        // The same key and version cannot be saved twice.
        assert_eq!(
            http(
                service.port,
                "POST",
                &format!("{api}/caches"),
                &auth,
                br#"{"key":"deps-1","version":"v1"}"#
            )
            .0,
            409
        );
    }

    #[test]
    fn unfinished_uploads_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("7.part"), "x").unwrap();
        fs::write(dir.path().join("7.json"), "{}").unwrap();
        fs::write(dir.path().join("8.bin"), "x").unwrap();
        fs::write(dir.path().join("8.json"), "{}").unwrap();
        sweep(dir.path());
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["8.bin", "8.json"]);
    }

    #[test]
    fn dropping_the_service_releases_its_listener() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let service = start(dir.path().to_path_buf(), None).unwrap();
        let listener = Arc::downgrade(&service.listeners[0]);
        drop(service);
        let deadline = Instant::now() + Duration::from_secs(2);
        while listener.upgrade().is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(listener.upgrade().is_none());
    }
}
