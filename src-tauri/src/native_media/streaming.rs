//! File-backed loopback transport. Neither the response planner nor this
//! transport collects a complete media body in native or JavaScript memory.
use crate::server_sync::media::MediaProvider;
use crate::native_log::logged;
use axum::{
    body::Body,
    extract::State,
    http::{header, Request, Response, StatusCode},
    Router,
};
use risunest_sync_connect::media::{MediaObject, REFRESH_PATH};
use std::{io, net::Ipv4Addr, path::PathBuf, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;
use tauri::Manager;

const CHUNK_BYTES: usize = 64 * 1024;
const MAX_TRANSFERS: usize = 8;

#[derive(Clone)]
struct Files {
    root: PathBuf,
    authority: String,
    prefix: String,
    slots: Arc<Semaphore>,
    remote: Arc<MediaProvider>,
    thumbnails: Arc<super::thumbnail::ThumbnailCache>,
}

pub(crate) struct MediaServer {
    files: Files,
    slots: Arc<Semaphore>,
    base_url: String,
    task: tauri::async_runtime::JoinHandle<()>,
}

pub(crate) struct MediaServerState(std::sync::Mutex<Result<MediaServer, String>>);

impl MediaServerState {
    pub(crate) fn begin_cleanup(&self) -> Result<(), String> {
        let state = self.0.lock().map_err(|_| "cleanup-media-busy")?;
        if let Ok(server) = state.as_ref() {
            server.files.thumbnails.close();
            server.slots.close();
            server.task.abort();
        }
        Ok(())
    }

    pub(crate) fn cleanup_drained(&self) -> Result<bool, String> {
        let mut state = self.0.lock().map_err(|_| "cleanup-media-busy")?;
        if state.as_ref().is_ok_and(|server| server.slots.available_permits() != MAX_TRANSFERS) {
            return Ok(false);
        }
        *state = Err("cleanup-pending".into());
        Ok(true)
    }

    fn ensure(&self) -> Result<String, String> {
        let mut state = self.0.lock().map_err(|_| "native-media-unavailable")?;
        let server = state.as_mut().map_err(|error| error.clone())?;
        if server.slots.is_closed() { return Err("cleanup-pending".into()); }
        if server.healthy() { return Ok(server.base_url.clone()); }
        if server.slots.available_permits() != MAX_TRANSFERS { return Err("native-media-busy".into()); }
        server.task.abort();
        let address = server.files.authority.parse::<std::net::SocketAddr>().map_err(|_| "native-media-unavailable")?;
        let mut listener = std::net::TcpListener::bind(address);
        for _ in 0..5 {
            if listener.is_ok() { break; }
            std::thread::sleep(Duration::from_millis(10));
            listener = std::net::TcpListener::bind(address);
        }
        let listener = listener.or_else(|_| std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .map_err(|_| "native-media-unavailable")?;
        let mut files = server.files.clone();
        let authority = listener.local_addr().map_err(|_| "native-media-unavailable")?.to_string();
        if authority != files.authority {
            files.remote = Arc::new(MediaProvider::new(files.root.clone(), format!("http://{authority}"))
                .map_err(|_| "native-media-unavailable")?);
            files.authority = authority;
        }
        let replacement = MediaServer::from_listener(listener, files).map_err(|_| "native-media-unavailable")?;
        let base_url = replacement.base_url.clone();
        *server = replacement;
        Ok(base_url)
    }

    pub(crate) fn reopen_after_cleanup(&self, root: PathBuf, cache: PathBuf) -> Result<(), String> {
        let server = MediaServer::start_with_cache(root, cache).map_err(|_| "cleanup-media-unavailable")?;
        *self.0.lock().map_err(|_| "cleanup-media-busy")? = Ok(server);
        Ok(())
    }

    pub(crate) fn initialize_after_cleanup(root: PathBuf, cache: PathBuf) -> Result<Self, String> {
        let server = MediaServer::start_with_cache(root, cache).map_err(|_| "cleanup-media-unavailable")?;
        Ok(Self(std::sync::Mutex::new(Ok(server))))
    }

    pub(crate) fn initialize(root: PathBuf, cache: PathBuf) -> Self {
        Self(std::sync::Mutex::new(MediaServer::start_with_cache(root, cache).map_err(|_| "native-media-unavailable".to_owned())))
    }
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MediaServer {
    fn healthy(&self) -> bool {
        use std::io::{Read, Write};
        let Ok(address) = self.files.authority.parse() else { return false; };
        let Ok(mut stream) = std::net::TcpStream::connect_timeout(&address, Duration::from_millis(250)) else { return false; };
        if stream.set_read_timeout(Some(Duration::from_millis(250))).is_err()
            || stream.set_write_timeout(Some(Duration::from_millis(250))).is_err() { return false; }
        let request = format!("GET {}health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", self.files.prefix, self.files.authority);
        if stream.write_all(request.as_bytes()).is_err() { return false; }
        let mut status = [0u8; 12];
        stream.read_exact(&mut status).is_ok() && &status == b"HTTP/1.1 204"
    }

    #[cfg(test)]
    pub(crate) fn test_base_url(&self) -> &str {
        &self.base_url
    }
    #[cfg(test)]
    pub(crate) fn start(root: PathBuf) -> io::Result<Self> {
        let cache = root.join("cache");
        Self::start_with_cache(root, cache)
    }

    fn start_with_cache(root: PathBuf, cache: PathBuf) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let authority = listener.local_addr()?.to_string();
        let prefix = format!("/{}/", uuid::Uuid::new_v4().simple());
        let remote = Arc::new(
            MediaProvider::new(root.clone(), format!("http://{authority}"))
                .map_err(|_| io::Error::other("media capability unavailable"))?,
        );
        let state = Files {
            root,
            authority,
            prefix,
            slots: Arc::new(Semaphore::new(MAX_TRANSFERS)),
            remote,
            thumbnails: Arc::new(super::thumbnail::ThumbnailCache::new(cache)),
        };
        Self::from_listener(listener, state)
    }

    fn from_listener(listener: std::net::TcpListener, state: Files) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let base_url = format!("http://{}{}", state.authority, state.prefix);
        let slots = state.slots.clone();
        let files = state.clone();
        let task = tauri::async_runtime::spawn(async move {
            let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                return;
            };
            let _ = axum::serve(listener, Router::new().fallback(serve).with_state(state)).await;
        });
        Ok(Self { base_url, task, slots, files })
    }
}

#[tauri::command]
pub(crate) fn native_media_base_url(
    state: tauri::State<'_, MediaServerState>,
) -> Result<String, String> { let _command = risunest_ir::wait_span!("cmd:native_media_base_url");
    logged("native_media_base_url", (|| {
        state
            .0
            .lock().map_err(|_| "native-media-unavailable".to_owned())?
            .as_ref()
            .map(|server| server.base_url.clone())
            .map_err(Clone::clone)
    })())
}

#[tauri::command]
pub(crate) async fn native_media_ensure(app: tauri::AppHandle) -> Result<String, String> { let _command = risunest_ir::wait_span!("cmd:native_media_ensure");
    logged("native_media_ensure", async move {
        tauri::async_runtime::spawn_blocking(move || app.state::<MediaServerState>().ensure())
            .await.map_err(|_| "native-media-unavailable".to_owned())?
    }.await)
}

fn empty(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, "0")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap()
}

async fn serve(State(state): State<Files>, request: Request<Body>) -> Response<Body> {
    // Exact authority prevents DNS rebinding; the per-process capability is
    // required even for local callers. Never expose a filesystem path or token
    // for the synchronization server here.
    if request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        != Some(&state.authority)
    {
        return empty(StatusCode::NOT_FOUND);
    }
    let path = request
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("");
    if path == format!("{}health", state.prefix) {
        return empty(if state.slots.is_closed() { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::NO_CONTENT });
    }
    if path.len() > 16384 {
        return empty(StatusCode::NOT_FOUND);
    }
    let (uri, remote, refresh, thumbnail) = if let Some(token) = path.strip_prefix(REFRESH_PATH) {
        let Ok(object) = state.remote.verify_refresh(token) else {
            return empty(StatusCode::NOT_FOUND);
        };
        let key = format!(
            "assets/objects/{}/{}",
            &object.hash[..2],
            &object.hash[2..]
        );
        let mut url =
            url::Url::parse(&format!("http://risuasset.localhost/{}", hex::encode(key))).unwrap();
        url.query_pairs_mut()
            .append_pair("mime", &object.mime)
            .append_pair("size", object.size.as_str());
        (url.to_string(), Some(object), true, false)
    } else if let Some(path) = path.strip_prefix(&state.prefix) {
        let uri = format!("http://risuasset.localhost/{path}");
        let Ok((uri, thumbnail)) = super::thumbnail::parse_request(&uri) else {
            return empty(StatusCode::NOT_FOUND);
        };
        let remote = super::decode_physical_key(&uri)
            .and_then(|key| super::cas_content_hash(&key))
            .and_then(|hash| {
                super::cas_descriptor(&uri).map(|(mime, size)| MediaObject {
                    hash,
                    mime,
                    size: size.into(),
                })
            });
        (uri, remote, false, thumbnail)
    } else {
        return empty(StatusCode::NOT_FOUND);
    };
    let Ok(uri) = uri.parse() else {
        return empty(StatusCode::NOT_FOUND);
    };
    let permit =
        match tokio::time::timeout(Duration::from_secs(30), state.slots.acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            _ => return empty(StatusCode::SERVICE_UNAVAILABLE),
        };
    let mut request = request.map(|_| ());
    *request.uri_mut() = uri;
    let (response, permit) = match tokio::task::spawn_blocking(move || {
        let response = (|| {
        if thumbnail {
            if let Some(response) = state.thumbnails.response(&state.root, request.clone()) {
                return response;
            }
        }
        let response = super::prepare_response(&state.root, request);
        if response.status() == StatusCode::NOT_FOUND {
            if let Some(object) = remote {
                return match state.remote.url(&object, refresh) {
                    Ok(url) => Response::builder()
                        .status(StatusCode::TEMPORARY_REDIRECT)
                        .header(header::LOCATION, url)
                        .header(header::CACHE_CONTROL, "no-store")
                        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                        .body(None)
                        .unwrap(),
                    Err(error) => Response::builder()
                        .status(
                            StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY),
                        )
                        .header(header::CACHE_CONTROL, "no-store")
                        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                        .body(None)
                        .unwrap(),
                };
            }
        }
        response
        })();
        (response, permit)
    })
    .await
    {
        Ok(response) => response,
        Err(_) => return empty(StatusCode::INTERNAL_SERVER_ERROR),
    };
    let (mut parts, reader) = response.into_parts();
    if thumbnail && (parts.status.is_success() || parts.status == StatusCode::NOT_MODIFIED) {
        parts.headers.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    }
    parts
        .headers
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    parts
        .headers
        .insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    let body = match reader {
        None => Body::empty(),
        Some(reader) => {
            let remaining = reader.limit();
            let reader = tokio::fs::File::from_std(reader.into_inner()).take(remaining);
            // The permit and file are released when the client disconnects or
            // the body finishes. Each poll reads at most one fixed-size chunk.
            let stream =
                futures::stream::try_unfold((reader, permit), |(mut reader, permit)| async move {
                    if reader.limit() == 0 {
                        return Ok::<_, io::Error>(None);
                    }
                    let mut bytes = vec![0; (CHUNK_BYTES as u64).min(reader.limit()) as usize];
                    let count = reader.read(&mut bytes).await?;
                    if count == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "media truncated",
                        ));
                    }
                    bytes.truncate(count);
                    Ok(Some((bytes, (reader, permit))))
                });
            Body::from_stream(stream)
        }
    };
    Response::from_parts(parts, body)
}

#[cfg(test)]
mod tests;
