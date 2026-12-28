//! Local transport for the resident workspace service.
//!
//! Requests use HTTP framing over an OS local stream, so the same Axum routes
//! and JSON contract serve both IPC and the optional TCP listener.

use anyhow::{Context, Result};
use axum::{body::Body, Router};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::Duration;
use tower::ServiceExt;

#[derive(Clone, Copy)]
pub(crate) struct LocalIpcRequest;

#[path = "resident_client_transport.rs"]
mod resident_client_transport;
#[path = "resident_file_queue.rs"]
mod resident_file_queue;
#[path = "resident_handover.rs"]
mod resident_handover;
#[path = "resident_lifecycle.rs"]
mod resident_lifecycle;
#[path = "resident_loading_gate.rs"]
mod resident_loading_gate;
#[path = "resident_rendezvous.rs"]
mod resident_rendezvous;

pub(crate) use resident_client_transport::*;
pub(crate) use resident_file_queue::*;
pub(crate) use resident_handover::*;
pub(crate) use resident_lifecycle::*;
pub(crate) use resident_loading_gate::*;
pub(crate) use resident_rendezvous::*;

#[cfg(test)]
async fn request_http(
    bind: &str,
    path: &str,
    body: Vec<u8>,
    root: &Path,
) -> Result<(StatusCode, Value)> {
    anyhow::ensure!(
        http_bind_is_loopback(Some(bind)),
        "resident HTTP fallback only connects to loopback addresses"
    );
    let identity_stream = tokio::net::TcpStream::connect(bind)
        .await
        .context("resident Membrick HTTP listener unavailable")?;
    let (identity_status, identity) =
        request_over_stream(identity_stream, "/health", Vec::new(), hyper::Method::GET)
            .await
            .context("could not verify resident HTTP workspace")?;
    anyhow::ensure!(
        identity_status.is_success(),
        "resident HTTP workspace identity check returned {identity_status}"
    );
    anyhow::ensure!(
        identity.get("workspace_id").and_then(Value::as_str)
            == Some(workspace_identity(root).as_str()),
        "resident HTTP listener belongs to a different workspace"
    );
    let stream = tokio::net::TcpStream::connect(bind)
        .await
        .context("resident Membrick HTTP listener unavailable")?;
    request_over_stream(stream, path, body, hyper::Method::POST).await
}

#[cfg(test)]
async fn request_over_stream<S>(
    stream: S,
    path: &str,
    body: Vec<u8>,
    method: hyper::Method,
) -> Result<(StatusCode, Value)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(hyper::header::HOST, "membrick.local")
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(hyper::body::Bytes::from(body)))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let bytes = response.into_body().collect().await?.to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| serde_json::json!({"detail": error.to_string()}));
    Ok((status, value))
}

#[cfg(test)]
async fn request(root: &Path, path: &str, body: Vec<u8>) -> Result<(StatusCode, Value)> {
    #[cfg(unix)]
    let stream = {
        let endpoint = socket_path(root)?;
        tokio::net::UnixStream::connect(endpoint)
            .await
            .context("resident Membrick IPC server unavailable")?
    };
    #[cfg(windows)]
    let stream = {
        let endpoint = pipe_name(root)?;
        tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)?
    };

    let io = TokioIo::new(stream);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = Request::post(path)
        .header(hyper::header::HOST, "membrick.local")
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(hyper::body::Bytes::from(body)))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let bytes = response.into_body().collect().await?.to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| serde_json::json!({"detail": error.to_string()}));
    Ok((status, value))
}

/// Serve the workspace endpoint until `shutdown` completes. On Unix the
/// socket file is removed on shutdown, so a stopped owner leaves no stale
/// endpoint behind.
#[cfg(unix)]
fn set_socket_permissions(endpoint: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let result = fs::set_permissions(endpoint, fs::Permissions::from_mode(0o600));
    socket_permissions_result(endpoint, result)
}

#[cfg(unix)]
fn socket_permissions_result(endpoint: &Path, result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
            verify_private_socket_parent(endpoint)
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn verify_private_socket_parent(endpoint: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let denied = || {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "cannot secure resident socket: chmod returned EINVAL and its parent is not owned and private",
        )
    };
    let Some(parent) = endpoint.parent() else {
        return Err(denied());
    };
    let metadata = fs::symlink_metadata(parent)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o777 != 0o700
    {
        return Err(denied());
    }
    Ok(())
}

/// The channels a resident opened before it asked for the project owner lock.
/// A resident takes the lock only when at least one of them works, so a
/// process that no client can reach never owns the project.
pub(crate) struct ResidentTransports {
    #[cfg(unix)]
    socket: Option<tokio::net::UnixListener>,
    #[cfg(unix)]
    endpoint: PathBuf,
    http: Option<tokio::net::TcpListener>,
    /// The HTTP listener moved off the configured port; the owner records it.
    http_relocated: bool,
    ipc_error: Option<String>,
    http_error: Option<String>,
    queue_error: Option<String>,
    /// The meeting folders whose queue this resident serves.
    queue_meetings: Vec<PathBuf>,
}

impl ResidentTransports {
    /// A Windows named pipe is created per connection once serving starts,
    /// so on Windows local IPC counts as available here.
    fn usable(&self) -> bool {
        #[cfg(unix)]
        let ipc = self.socket.is_some();
        #[cfg(windows)]
        let ipc = true;
        ipc || self.http.is_some() || self.queue_error.is_none()
    }

    /// Fail before the owner lock when no client could reach this resident.
    pub(crate) fn ensure_usable(self) -> Result<Self> {
        if self.usable() {
            return Ok(self);
        }
        let describe = |error: &Option<String>| error.as_deref().unwrap_or("unavailable").to_owned();
        anyhow::bail!(
            "no usable resident transport, so this resident will not own the project: \
             IPC socket: {}; HTTP: {}; file queue: {}. Allow one of them in the sandbox",
            describe(&self.ipc_error),
            describe(&self.http_error),
            describe(&self.queue_error),
        )
    }
}

impl Drop for ResidentTransports {
    /// A resident that never served removes the socket file it created. The
    /// name carries this process's id, so it can never be another resident's.
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.socket.take().is_some() {
            let _ = fs::remove_file(&self.endpoint);
        }
    }
}

/// The meeting folders whose file queue this resident can serve, in client
/// order, or why none can be used.
fn probe_file_queues(root: &Path) -> std::result::Result<Vec<PathBuf>, String> {
    let (meetings, mut skipped) = usable_rendezvous_dirs(root);
    let mut usable = Vec::new();
    for meeting in meetings {
        match probe_file_queue_in(&meeting) {
            Ok(()) => usable.push(meeting),
            Err(error) => skipped.push(format!("{}: {error:#}", meeting.display())),
        }
    }
    if usable.is_empty() {
        Err(skipped.join("; "))
    } else {
        Ok(usable)
    }
}

/// Check that clients can hand requests through one meeting folder's queue.
fn probe_file_queue_in(meeting: &Path) -> Result<()> {
    let (pending, _, _) = queue_dirs_in(meeting)?;
    let requests = pending
        .parent()
        .ok_or_else(|| anyhow::anyhow!("file-queue folder has no parent"))?;
    let probe = requests.join(format!(".probe-{}", std::process::id()));
    fs::write(&probe, b"")
        .with_context(|| format!("cannot write {}", requests.display()))?;
    fs::remove_file(&probe)?;
    Ok(())
}

/// Open every channel a client may use, without touching the project's
/// stores, its settings or the record clients read. Call this before taking
/// the owner lock.
pub(crate) async fn bind_resident_transports(
    root: &Path,
    http_bind: Option<&str>,
    auto_http_port: bool,
) -> Result<ResidentTransports> {
    #[cfg(unix)]
    let bind_socket = |path: &Path| tokio::net::UnixListener::bind(path);
    #[cfg(windows)]
    let bind_socket = ();
    bind_resident_transports_with(root, http_bind, auto_http_port, bind_socket).await
}

/// [`bind_resident_transports`] with the socket bind supplied, so tests can
/// refuse it the way a sandbox does.
async fn bind_resident_transports_with(
    root: &Path,
    http_bind: Option<&str>,
    auto_http_port: bool,
    #[cfg(unix)] bind_socket: impl FnOnce(&Path) -> std::io::Result<tokio::net::UnixListener>,
    #[cfg(windows)] _bind_socket: (),
) -> Result<ResidentTransports> {
    let (http, http_relocated, http_error) = match http_bind {
        Some(bind) => match select_resident_http_listener(bind, auto_http_port).await {
            Ok((listener, relocated)) => (Some(listener), relocated, None),
            Err(error) => {
                tracing::warn!(
                    "resident HTTP listener unavailable; continuing with local transports: {error}"
                );
                (None, false, Some(format!("{error:#}")))
            }
        },
        None => (None, false, Some("not configured".to_owned())),
    };
    let (queue_meetings, queue_error) = match probe_file_queues(root) {
        Ok(meetings) => (meetings, None),
        Err(error) => {
            tracing::warn!("resident file queue unavailable: {error}");
            (Vec::new(), Some(error))
        }
    };
    #[cfg(unix)]
    {
        let endpoint = new_socket_path(root)?;
        if endpoint.exists() {
            // Do not unlink a live owner's socket. Remove only a stale socket
            // path left behind after its process exited; bind below remains
            // the final arbiter if multiple starters race here.
            if tokio::net::UnixStream::connect(&endpoint).await.is_ok() {
                anyhow::bail!("a resident Membrick service already owns this workspace");
            }
            std::fs::remove_file(&endpoint)?;
        }
        let (socket, ipc_error) = match bind_socket(&endpoint) {
            Ok(listener) => (Some(listener), None),
            Err(error) => {
                tracing::warn!("resident IPC socket unavailable: {error}");
                (None, Some(error.to_string()))
            }
        };
        let transports = ResidentTransports {
            socket,
            endpoint,
            http,
            http_relocated,
            ipc_error,
            http_error,
            queue_error,
            queue_meetings,
        };
        if transports.socket.is_some() {
            if let Err(error) = set_socket_permissions(&transports.endpoint) {
                // Dropping the transports removes the unsecured socket.
                let endpoint = transports.endpoint.clone();
                drop(transports);
                return Err(error).with_context(|| {
                    format!("could not secure resident socket {}", endpoint.display())
                });
            }
        }
        Ok(transports)
    }
    #[cfg(windows)]
    {
        let _ = root;
        Ok(ResidentTransports {
            http,
            http_relocated,
            ipc_error: None,
            http_error,
            queue_error,
            queue_meetings,
        })
    }
}

/// Bind the channels and serve, for tests. The resident binds first, takes
/// the owner lock, then calls [`serve_with_transports`].
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve(
    router: Router,
    root: &Path,
    shutdown: impl std::future::Future<Output = Option<LifecycleGate>>,
    http_bind: Option<&str>,
    auto_http_port: bool,
    settings_path: Option<&Path>,
    load: Option<tokio::sync::watch::Receiver<ResidentLoad>>,
    service_registration: Option<ServiceRegistration>,
) -> Result<Option<LifecycleGate>> {
    let transports = bind_resident_transports(root, http_bind, auto_http_port).await?;
    serve_with_transports(
        transports,
        router,
        root,
        shutdown,
        http_bind,
        auto_http_port,
        settings_path,
        load,
        service_registration,
    )
    .await
}

/// Announce each served queue, so a client that cannot reach this resident
/// any other way publishes there instead of starting another resident. Call
/// this only once the socket record or pipe exists: a client that sees a
/// served queue concludes the resident has no other endpoint it can use.
fn announce_served_queues(queue_meetings: &[PathBuf]) -> Vec<std::fs::File> {
    queue_meetings
        .iter()
        .filter_map(|meeting| match hold_queue_served(meeting) {
            Ok(file) => Some(file),
            Err(error) => {
                tracing::warn!(
                    "could not mark {} as served: {error:#}",
                    meeting.display()
                );
                None
            }
        })
        .collect()
}

/// Serve on channels already opened by [`bind_resident_transports`]. The
/// caller holds the project owner lock, so this records the socket and any
/// relocated HTTP port, and recovers the previous owner's queue claims.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_with_transports(
    mut transports: ResidentTransports,
    router: Router,
    root: &Path,
    shutdown: impl std::future::Future<Output = Option<LifecycleGate>>,
    http_bind: Option<&str>,
    auto_http_port: bool,
    settings_path: Option<&Path>,
    load: Option<tokio::sync::watch::Receiver<ResidentLoad>>,
    service_registration: Option<ServiceRegistration>,
) -> Result<Option<LifecycleGate>> {
    tokio::pin!(shutdown);
    let queue_meetings = std::mem::take(&mut transports.queue_meetings);
    let cleanup_meetings = queue_meetings.clone();
    match tokio::task::spawn_blocking(move || {
        let (mut recovered, mut expired) = (0, 0);
        for meeting in &cleanup_meetings {
            recovered += recover_interrupted_claims_in(meeting)?;
            expired += cleanup_expired_queue_files_in(meeting, std::time::SystemTime::now())?;
        }
        Ok::<_, anyhow::Error>((recovered, expired))
    })
    .await
    {
        Ok(Ok((recovered, expired))) if recovered > 0 || expired > 0 => tracing::info!(
            "recovered {recovered} interrupted file-queue requests and removed {expired} expired queue files"
        ),
        Ok(Ok(_)) => {}
        Ok(Err(error)) => tracing::warn!("file-queue startup cleanup failed: {error:#}"),
        Err(error) => tracing::warn!("file-queue startup cleanup worker failed: {error}"),
    }
    let mut http_listener = transports.http.take();
    if transports.http_relocated {
        if let (Some(listener), Some(bind)) = (http_listener.as_ref(), http_bind) {
            if let Err(error) = persist_selected_http_bind(listener, bind, settings_path) {
                tracing::warn!(
                    "resident HTTP listener unavailable; continuing with local transports: {error:#}"
                );
                http_listener = None;
            }
        }
    }
    if let Some(listener) = http_listener.as_ref() {
        tracing::info!(
            "Membrick resident HTTP listening on {}",
            listener.local_addr()?
        );
    }
    let (http_addr_tx, http_addr_rx) = tokio::sync::watch::channel(
        http_listener
            .as_ref()
            .and_then(|listener| listener.local_addr().ok()),
    );
    let registration_task = service_registration.map(|registration| {
        let load = load.clone();
        let root_id = workspace_identity(root);
        tokio::spawn(async move {
            if let Some(mut load) = load {
                if load
                    .wait_for(|state| !matches!(state, ResidentLoad::Loading))
                    .await
                    .is_err()
                    || matches!(*load.borrow(), ResidentLoad::Failed(_))
                {
                    return;
                }
            }
            resident_registration_loop(registration, http_addr_rx, root_id).await;
        })
    });
    let queue_wakeup = std::sync::Arc::new(tokio::sync::Notify::new());
    // Record the socket before announcing the served queues, so a client
    // that sees a served queue can already reach this resident by socket
    // instead of failing its first call against a resident part-way up.
    // The previous-owner check comes first: bailing after overwriting the
    // record would point clients at a socket that is about to vanish.
    #[cfg(unix)]
    let (listener, endpoint, bound_inode) = {
        use std::os::unix::fs::MetadataExt;
        let endpoint = transports.endpoint.clone();
        // A previous resident's socket is stale once this process owns the
        // workspace, unless that resident still answers.
        if let Ok(previous) = read_resident_record(root) {
            if previous.pid != std::process::id()
                && tokio::net::UnixStream::connect(&previous.socket)
                    .await
                    .is_ok()
            {
                anyhow::bail!("a resident Membrick service already owns this workspace");
            }
            if previous.socket != endpoint {
                let _ = std::fs::remove_file(&previous.socket);
            }
        }
        // Builds before per-start names used one fixed name per project.
        let _ =
            std::fs::remove_file(runtime_dir(root)?.join(format!("{}.sock", instance_name(root))));
        let listener = transports.socket.take();
        // Remember which socket file this process created, so shutdown never
        // removes a newer owner's endpoint at the same path.
        let bound_inode = listener
            .as_ref()
            .and_then(|_| std::fs::metadata(&endpoint).ok())
            .map(|metadata| metadata.ino());
        if listener.is_some() {
            let record = ResidentRecord {
                pid: std::process::id(),
                socket: endpoint.clone(),
            };
            if let Err(error) = write_resident_record(root, &record) {
                tracing::warn!("could not record the resident socket; clients will use HTTP or the file queue: {error:#}");
            }
        }
        (listener, endpoint, bound_inode)
    };
    // The same order on Windows: create the pipe before announcing the queues.
    #[cfg(windows)]
    let (endpoint, mut first_server) = {
        let endpoint = pipe_name(root)?;
        let server = tokio::net::windows::named_pipe::ServerOptions::new().create(&endpoint)?;
        (endpoint, Some(server))
    };
    // Released as soon as the serve loop stops.
    let served_queues = announce_served_queues(&queue_meetings);
    // One watcher per served queue. Fast recovery scans cover any queue
    // whose watcher could not start.
    let mut queue_watchers = Vec::with_capacity(queue_meetings.len());
    for meeting in &queue_meetings {
        match queue_dirs_in(meeting) {
            Ok((pending, _, _)) => match watch_directory(&pending, queue_wakeup.clone()) {
                Ok(watcher) => queue_watchers.push(watcher),
                Err(error) => tracing::warn!(
                    "resident queue watcher unavailable for {}; using recovery scans: {error}",
                    meeting.display()
                ),
            },
            Err(error) => tracing::warn!(
                "resident queue setup failed for {}; using recovery scans: {error:#}",
                meeting.display()
            ),
        }
        tracing::info!("Membrick resident file queue serving {}", meeting.display());
    }
    let _queue_watcher = (queue_watchers.len() == queue_meetings.len()).then_some(queue_watchers);
    let mut connections = ResidentConnections::default();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut listener = listener;
        let _ = std::fs::remove_file(starting_path(root)?);
        if listener.is_some() {
            tracing::info!("Membrick resident IPC listening on {}", endpoint.display());
        }
        let recovery_period = if _queue_watcher.is_some() {
            std::time::Duration::from_secs(1)
        } else {
            std::time::Duration::from_millis(20)
        };
        let mut recovery = tokio::time::interval(recovery_period);
        let mut queue_cleanup = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(15 * 60),
            std::time::Duration::from_secs(15 * 60),
        );
        let mut http_retry = tokio::time::interval(std::time::Duration::from_secs(2));
        http_retry.tick().await;
        let shutdown_gate = loop {
            tokio::select! {
                accepted = async {
                    match listener.as_ref() {
                        Some(listener) => listener.accept().await.map(Some),
                        None => std::future::pending().await,
                    }
                } => match accepted {
                    Ok(Some((stream, _))) => connections.serve_stream(router.clone(), stream, true),
                    Ok(None) => unreachable!(),
                    Err(error) => {
                        tracing::warn!("resident IPC listener failed; continuing with file queue: {error}");
                        listener = None;
                    },
                },
                accepted = async {
                    match http_listener.as_ref() {
                        Some(listener) => listener.accept().await.map(Some),
                        None => std::future::pending().await,
                    }
                } => match accepted {
                    Ok(Some((stream, _))) => connections.serve_stream(router.clone(), stream, http_bind_is_loopback(http_bind)),
                    Ok(None) => unreachable!(),
                    Err(error) => {
                        tracing::warn!("resident HTTP listener stopped: {error}");
                        http_listener = None;
                        http_addr_tx.send_replace(None);
                    },
                },
                _ = http_retry.tick(), if http_listener.is_none() && http_bind.is_some() => {
                    match bind_resident_http(http_bind.unwrap(), auto_http_port, settings_path).await {
                        Ok(listener) => match listener.local_addr() {
                            Ok(addr) => {
                                tracing::info!("Membrick resident HTTP listening on {addr}");
                                http_addr_tx.send_replace(Some(addr));
                                http_listener = Some(listener);
                            }
                            Err(error) => tracing::warn!("could not read resident HTTP listener address: {error}"),
                        },
                        Err(error) => tracing::warn!("resident HTTP listener retry failed: {error}"),
                    }
                },
                _ = queue_wakeup.notified(), if resident_load_finished(load.as_ref()) => if let Err(error) = process_queues_once(&router, &queue_meetings).await {
                    tracing::warn!("resident file-queue poll failed: {error:#}");
                },
                _ = recovery.tick() => if resident_load_finished(load.as_ref()) { if let Err(error) = process_queues_once(&router, &queue_meetings).await {
                    tracing::warn!("resident file-queue recovery scan failed: {error:#}");
                } },
                _ = queue_cleanup.tick() => {
                    let cleanup_meetings = queue_meetings.clone();
                    match tokio::task::spawn_blocking(move || {
                        cleanup_meetings.iter().try_fold(0, |removed, meeting| {
                            Ok::<_, anyhow::Error>(removed + cleanup_expired_queue_files_in(meeting, std::time::SystemTime::now())?)
                        })
                    }).await {
                        Ok(Ok(removed)) if removed > 0 => tracing::info!("removed {removed} expired file-queue artifacts"),
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => tracing::warn!("file-queue cleanup failed: {error:#}"),
                        Err(error) => tracing::warn!("file-queue cleanup worker failed: {error}"),
                    }
                }
                result = connections.tasks.join_next(), if !connections.tasks.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::warn!("resident connection task failed: {error}");
                    }
                }
                gate = &mut shutdown => break gate,
            }
        };
        // Stop announcing the queues first: nothing reads them from here on.
        drop(served_queues);
        drop(http_listener);
        drop(listener);
        if let Some(task) = registration_task {
            task.abort();
        }
        connections.shutdown().await;
        if bound_inode.is_some()
            && std::fs::metadata(&endpoint)
                .is_ok_and(|metadata| Some(metadata.ino()) == bound_inode)
        {
            let _ = std::fs::remove_file(&endpoint);
        }
        remove_resident_record(root);
        tracing::info!("Membrick resident stopped on {}", endpoint.display());
        Ok(shutdown_gate)
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;
        tracing::info!("Membrick resident IPC listening on {endpoint}");
        let recovery_period = if _queue_watcher.is_some() {
            std::time::Duration::from_secs(1)
        } else {
            std::time::Duration::from_millis(20)
        };
        let mut recovery = tokio::time::interval(recovery_period);
        let mut queue_cleanup = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(15 * 60),
            std::time::Duration::from_secs(15 * 60),
        );
        let mut http_retry = tokio::time::interval(std::time::Duration::from_secs(2));
        http_retry.tick().await;
        let shutdown_gate = loop {
            let server = match first_server.take() {
                Some(server) => server,
                None => ServerOptions::new().create(&endpoint)?,
            };
            let _ = std::fs::remove_file(starting_path(root)?);
            tokio::select! {
                connected = server.connect() => {
                    connected?;
                    connections.serve_stream(router.clone(), server, true);
                }
                accepted = async {
                    match http_listener.as_ref() {
                        Some(listener) => listener.accept().await.map(Some),
                        None => std::future::pending().await,
                    }
                } => match accepted {
                    Ok(Some((stream, _))) => {
                        connections.serve_stream(router.clone(), stream, http_bind_is_loopback(http_bind))
                    }
                    Ok(None) => unreachable!(),
                    Err(error) => {
                        tracing::warn!("resident HTTP listener stopped: {error}");
                        http_listener = None;
                        http_addr_tx.send_replace(None);
                    },
                },
                _ = http_retry.tick(), if http_listener.is_none() && http_bind.is_some() => {
                    match bind_resident_http(http_bind.unwrap(), auto_http_port, settings_path).await {
                        Ok(listener) => match listener.local_addr() {
                            Ok(addr) => {
                                tracing::info!("Membrick resident HTTP listening on {addr}");
                                http_addr_tx.send_replace(Some(addr));
                                http_listener = Some(listener);
                            }
                            Err(error) => tracing::warn!("could not read resident HTTP listener address: {error}"),
                        },
                        Err(error) => tracing::warn!("resident HTTP listener retry failed: {error}"),
                    }
                },
                _ = queue_wakeup.notified(), if resident_load_finished(load.as_ref()) => if let Err(error) = process_queues_once(&router, &queue_meetings).await {
                    tracing::warn!("resident file-queue poll failed: {error:#}");
                },
                _ = recovery.tick() => if resident_load_finished(load.as_ref()) { if let Err(error) = process_queues_once(&router, &queue_meetings).await {
                    tracing::warn!("resident file-queue recovery scan failed: {error:#}");
                } },
                _ = queue_cleanup.tick() => {
                    let cleanup_meetings = queue_meetings.clone();
                    match tokio::task::spawn_blocking(move || {
                        cleanup_meetings.iter().try_fold(0, |removed, meeting| {
                            Ok::<_, anyhow::Error>(removed + cleanup_expired_queue_files_in(meeting, std::time::SystemTime::now())?)
                        })
                    }).await {
                        Ok(Ok(removed)) if removed > 0 => tracing::info!("removed {removed} expired file-queue artifacts"),
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => tracing::warn!("file-queue cleanup failed: {error:#}"),
                        Err(error) => tracing::warn!("file-queue cleanup worker failed: {error}"),
                    }
                }
                result = connections.tasks.join_next(), if !connections.tasks.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::warn!("resident connection task failed: {error}");
                    }
                }
                gate = &mut shutdown => break gate,
            }
        };
        // Stop announcing the queues first: nothing reads them from here on.
        drop(served_queues);
        drop(http_listener);
        if let Some(task) = registration_task {
            task.abort();
        }
        connections.shutdown().await;
        Ok(shutdown_gate)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ServiceRegistration {
    pub(crate) dispatcher_url: String,
    pub(crate) token: String,
    pub(crate) heartbeat_interval_ms: u64,
}

pub(crate) fn managed_resident_stops_when_idle(
    managed: bool,
    registration_configured: bool,
) -> bool {
    managed && !registration_configured
}

pub(crate) fn valid_heartbeat_interval_ms(interval_ms: u64) -> bool {
    (1_000..=10_000).contains(&interval_ms)
}

async fn resident_url_for_dispatcher(
    bind_addr: std::net::SocketAddr,
    dispatcher_url: &str,
) -> Result<String> {
    let dispatcher = reqwest::Url::parse(dispatcher_url)?;
    let dispatcher_port = dispatcher
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("dispatcher URL has no port"))?;
    let host = dispatcher
        .host_str()
        .map(|host| host.trim_matches(['[', ']']).to_owned())
        .ok_or_else(|| anyhow::anyhow!("dispatcher URL has no host"))?;
    let addresses = tokio::net::lookup_host((host.as_str(), dispatcher_port))
        .await?
        .collect::<Vec<_>>();
    let remote = addresses
        .into_iter()
        .find(|address| address.is_ipv4() == bind_addr.is_ipv4())
        .ok_or_else(|| {
            anyhow::anyhow!("dispatcher host has no address matching the resident listener family")
        })?;
    let route_ip = if bind_addr.ip().is_unspecified() || bind_addr.ip().is_loopback() {
        let socket = tokio::net::UdpSocket::bind(if bind_addr.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })
        .await?;
        socket.connect(remote).await?;
        socket.local_addr()?.ip()
    } else {
        bind_addr.ip()
    };
    if bind_addr.ip().is_loopback() && !route_ip.is_loopback() {
        anyhow::bail!(
            "resident_http_bind is loopback-only but the dispatcher is remote; bind the resident to a private network interface"
        );
    }
    let ip = route_ip;
    anyhow::ensure!(
        !ip.is_unspecified(),
        "could not determine a routable resident address"
    );
    Ok(format!(
        "http://{}",
        std::net::SocketAddr::new(ip, bind_addr.port())
    ))
}

async fn resident_registration_loop(
    registration: ServiceRegistration,
    mut http_addr: tokio::sync::watch::Receiver<Option<std::net::SocketAddr>>,
    worker_id: String,
) {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::error!("could not create membrick-service registration client: {error}");
            return;
        }
    };
    let endpoint = format!("{}/api/worker/heartbeat", registration.dispatcher_url);
    let mut failures = 0u64;
    loop {
        let current_http_addr = { *http_addr.borrow() };
        if let Some(bind_addr) = current_http_addr {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                resident_url_for_dispatcher(bind_addr, &registration.dispatcher_url),
            )
            .await
            .map_err(|_| anyhow::anyhow!("dispatcher DNS/address selection timed out"))
            .and_then(|result| result);
            match result {
                Ok(resident_url) => {
                    let payload = serde_json::json!({
                        "worker_id": worker_id,
                        "addr": resident_url,
                        "base_path": "",
                    });
                    match client
                        .post(&endpoint)
                        .header("x-service-token", &registration.token)
                        .json(&payload)
                        .send()
                        .await
                        .and_then(reqwest::Response::error_for_status)
                    {
                        Ok(_) if failures > 0 => {
                            tracing::info!(
                                "membrick-service registration recovered after {failures} failures"
                            );
                            failures = 0;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            failures += 1;
                            log_registration_failure(failures, &error);
                        }
                    }
                }
                Err(error) => {
                    failures += 1;
                    log_registration_failure(failures, &error);
                }
            }
        } else {
            failures += 1;
            if failures == 1 || failures.is_multiple_of(12) {
                tracing::warn!(
                    attempt = failures,
                    "membrick-service registration waiting for the resident HTTP listener"
                );
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(registration.heartbeat_interval_ms)) => {}
            changed = http_addr.changed() => if changed.is_err() { return; },
        }
    }
}

fn log_registration_failure(failures: u64, error: &impl std::fmt::Display) {
    if failures == 1 || failures.is_multiple_of(12) {
        tracing::warn!(
            attempt = failures,
            "membrick-service registration failed: {error}"
        );
    }
}

async fn bind_resident_http(
    bind: &str,
    auto_port: bool,
    settings_path: Option<&Path>,
) -> Result<tokio::net::TcpListener> {
    let (listener, relocated) = select_resident_http_listener(bind, auto_port).await?;
    if relocated {
        persist_selected_http_bind(&listener, bind, settings_path)?;
    }
    Ok(listener)
}

/// Record the port chosen after the configured one was taken. Only the
/// project owner may do this, so a resident that loses the owner lock never
/// rewrites the live owner's settings.
fn persist_selected_http_bind(
    listener: &tokio::net::TcpListener,
    requested: &str,
    settings_path: Option<&Path>,
) -> Result<()> {
    let actual = listener.local_addr()?;
    let Some(settings_path) = settings_path else {
        anyhow::bail!("automatic resident HTTP port selection requires a settings file");
    };
    persist_resident_http_bind(settings_path, actual)
        .context("could not persist the resident HTTP port selected after a bind conflict")?;
    tracing::info!(
        "resident HTTP port in {requested} was occupied; using {}",
        actual.port()
    );
    Ok(())
}

/// Bind the resident HTTP listener without recording anything. The flag says
/// whether the listener moved to another port because the configured one was
/// taken.
async fn select_resident_http_listener(
    bind: &str,
    auto_port: bool,
) -> Result<(tokio::net::TcpListener, bool)> {
    match tokio::net::TcpListener::bind(bind).await {
        Ok(listener) => Ok((listener, false)),
        Err(error) if auto_port && error.kind() == std::io::ErrorKind::AddrInUse => {
            let requested: std::net::SocketAddr = bind.parse().with_context(|| {
                format!(
                    "automatic resident HTTP port selection requires an IP:port bind, got {bind}"
                )
            })?;
            const FIRST_PORT: u16 = 8465;
            const LAST_PORT: u16 = 9999;
            let count = u32::from(LAST_PORT - FIRST_PORT) + 1;
            let preferred_offset = requested.port().saturating_sub(FIRST_PORT) as u32;
            for offset in 1..count {
                let port = FIRST_PORT + ((preferred_offset + offset) % count) as u16;
                let candidate = std::net::SocketAddr::new(requested.ip(), port);
                match tokio::net::TcpListener::bind(candidate).await {
                    Ok(listener) => return Ok((listener, true)),
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error).context(format!(
                "no available resident HTTP port in {FIRST_PORT}..={LAST_PORT}"
            ))
        }
        Err(error) => Err(error.into()),
    }
}

fn persist_resident_http_bind(settings_path: &Path, bind: std::net::SocketAddr) -> Result<()> {
    let contents = fs::read_to_string(&settings_path)
        .with_context(|| format!("could not read {}", settings_path.display()))?;
    let mut settings = contents
        .parse::<toml_edit::DocumentMut>()
        .with_context(|| format!("could not parse {}", settings_path.display()))?;
    let table = settings.as_table_mut();
    table.insert("resident_http_bind", toml_edit::value(bind.to_string()));
    table.insert(
        "dashboard_url",
        toml_edit::value(format!("http://{bind}/dashboard")),
    );

    let temporary = settings_path.with_file_name(format!(
        ".server.toml.{}.{}.tmp",
        std::process::id(),
        bind.port()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .with_context(|| format!("could not create {}", temporary.display()))?;
    if let Err(error) = file.write_all(settings.to_string().as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    drop(file);
    #[cfg(windows)]
    if settings_path.exists() {
        fs::remove_file(&settings_path)?;
    }
    if let Err(error) = fs::rename(&temporary, &settings_path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

#[derive(Default)]
struct ResidentConnections {
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
    tasks: tokio::task::JoinSet<()>,
}

impl ResidentConnections {
    fn serve_stream<S>(&mut self, router: Router, stream: S, trusted_local: bool)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let shutdown = self
            .shutdown
            .get_or_insert_with(|| tokio::sync::watch::channel(false).0);
        let mut shutdown = shutdown.subscribe();
        self.tasks.spawn(async move {
            let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                let router = router.clone();
                async move {
                    let mut request = request.map(Body::new);
                    if trusted_local {
                        request.extensions_mut().insert(LocalIpcRequest);
                    }
                    let response = router
                        .oneshot(request)
                        .await
                        .unwrap_or_else(|never| match never {});
                    Ok::<Response<Body>, std::convert::Infallible>(response)
                }
            });
            let io = TokioIo::new(stream);
            let connection =
                hyper::server::conn::http1::Builder::new().serve_connection(io, service);
            tokio::pin!(connection);
            tokio::select! {
                result = &mut connection => {
                    if let Err(error) = result {
                        tracing::debug!("resident connection ended: {error}");
                    }
                }
                _ = shutdown.changed() => {
                    connection.as_mut().graceful_shutdown();
                    if let Err(error) = connection.await {
                        tracing::debug!("resident connection ended during graceful shutdown: {error}");
                    }
                }
            }
        });
    }

    async fn shutdown(&mut self) {
        if let Some(shutdown) = &self.shutdown {
            shutdown.send_replace(true);
        }
        while let Some(result) = self.tasks.join_next().await {
            if let Err(error) = result {
                tracing::warn!("resident connection task failed: {error}");
            }
        }
    }
}

#[cfg(test)]
fn serve_stream<S>(router: Router, stream: S, trusted_local: bool)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |request: Request<Incoming>| {
            let router = router.clone();
            async move {
                let mut request = request.map(Body::new);
                if trusted_local {
                    request.extensions_mut().insert(LocalIpcRequest);
                }
                let response = router
                    .oneshot(request)
                    .await
                    .unwrap_or_else(|never| match never {});
                Ok::<Response<Body>, std::convert::Infallible>(response)
            }
        });
        let io = TokioIo::new(stream);
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(io, service)
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        routing::{get, post},
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "membrick-local-ipc-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// A folder short enough that a socket fits inside its project
        /// runtime directory. macOS `temp_dir()` is already too long.
        #[cfg(unix)]
        fn short() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = Path::new("/tmp").canonicalize().unwrap().join(format!(
                "mbt-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            remove_shared_meetings_for_test(&self.0);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The resident watches `pending` and scans the queue on every event, and
    /// every scan prepares the queue folders. Rewriting their permissions
    /// changes the folders, which wakes the watcher again, so an idle resident
    /// would scan in a loop.
    #[cfg(unix)]
    #[test]
    fn preparing_existing_queue_dirs_leaves_them_unchanged() {
        use std::os::unix::fs::MetadataExt;
        let root = TempDir::new();
        let (pending, claimed, responses) = queue_dirs(&root.0).unwrap();
        let base = pending.parent().unwrap().to_path_buf();
        let change_times = || {
            [&base, &pending, &claimed, &responses]
                .map(|directory| std::fs::metadata(directory).unwrap().ctime_nsec())
        };
        let before = change_times();
        std::thread::sleep(std::time::Duration::from_millis(20));

        queue_dirs(&root.0).unwrap();

        assert_eq!(
            change_times(),
            before,
            "preparing the queue changed its folders"
        );
    }

    #[cfg(unix)]
    #[test]
    fn socket_chmod_einval_is_allowed_only_in_private_owned_parent() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::short();
        let endpoint = root.0.join("resident.sock");
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let einval = || Err(std::io::Error::from_raw_os_error(libc::EINVAL));

        assert!(socket_permissions_result(&endpoint, einval()).is_ok());

        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o750)).unwrap();
        let error = socket_permissions_result(&endpoint, einval()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let symlink_parent = root.0.join("runtime-link");
        std::os::unix::fs::symlink(&root.0, &symlink_parent).unwrap();
        let error =
            socket_permissions_result(&symlink_parent.join("resident.sock"), einval()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn socket_permission_errors_other_than_einval_remain_fatal() {
        let root = TempDir::short();
        let endpoint = root.0.join("resident.sock");
        let error = std::io::Error::from_raw_os_error(libc::EACCES);

        let returned = socket_permissions_result(&endpoint, Err(error)).unwrap_err();

        assert_eq!(returned.raw_os_error(), Some(libc::EACCES));
    }

    #[test]
    fn resident_runtime_paths_are_project_local() {
        #[cfg(unix)]
        let directory = TempDir::short();
        #[cfg(windows)]
        let directory = TempDir::new();
        let root = directory.0.join("project");
        std::fs::create_dir_all(&root).unwrap();

        let runtime = root.join(".membrick").join("runtime");
        assert_eq!(runtime_dir(&root).unwrap(), runtime);
        assert_eq!(
            starting_path(&root).unwrap().parent(),
            Some(runtime.as_path())
        );
        assert_eq!(
            starting_lock_path(&starting_path(&root).unwrap()).parent(),
            Some(runtime.as_path())
        );
        assert_eq!(
            resident_log_path(&root).unwrap(),
            runtime.join("resident.log")
        );
        #[cfg(unix)]
        assert_eq!(
            new_socket_path(&root).unwrap().parent(),
            Some(runtime.as_path())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    /// Replays `ProviderSessionLease::acquire`, which creates each file and
    /// only then locks it, against the resident's periodic lease scan, which
    /// runs without the lifecycle lock.
    #[test]
    fn reveals_bug_lease_scan_deletes_a_lease_before_its_owner_locks_it() {
        let directory = TempDir::new();
        let leases = directory.0.join("provider-leases");
        std::fs::create_dir_all(&leases).unwrap();
        let open_new = |path: &Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap()
        };

        let marker_path = leases.join("1-1-0.starting");
        let marker = open_new(&marker_path);
        provider_session_is_active(&leases).unwrap();
        marker.try_lock().unwrap();
        let lease = open_new(&leases.join("1-1-0.lease"));
        provider_session_is_active(&leases).unwrap();
        lease.try_lock().unwrap();
        drop(marker);
        let _ = std::fs::remove_file(&marker_path);

        assert!(
            provider_session_is_active(&leases).unwrap(),
            "a provider holding a locked lease must keep the resident alive"
        );
    }

    #[test]
    fn crashed_client_lease_is_recovered_after_its_os_lock_is_released() {
        let directory = TempDir::new();
        let leases = directory.0.join("provider-leases");
        std::fs::create_dir_all(&leases).unwrap();
        let stale = leases.join("dead-client.lease");
        std::fs::write(&stale, b"provider=memory-client").unwrap();

        assert!(!provider_session_is_active(&leases).unwrap());
        remove_released_provider_leases(&leases).unwrap();
        assert!(
            !stale.exists(),
            "an unlocked lease left by a crashed client is stale"
        );
    }

    /// A signal-driven stop must hold the lifecycle lock through flush, as
    /// the lease-driven stop does. Otherwise a client registers during the
    /// flush and starts a replacement that loses the owner lock and exits.
    #[test]
    fn reveals_bug_signal_shutdown_does_not_hold_the_lifecycle_lock() {
        let directory = TempDir::new();
        let leases = directory.0.join(".membrick/runtime/provider-leases");
        std::fs::create_dir_all(&leases).unwrap();
        let provider = std::fs::File::create(leases.join("1-1-0.lease")).unwrap();
        provider.try_lock().unwrap();

        let gate = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(resident_shutdown(&directory.0, true, async {}));

        assert!(
            gate.is_some(),
            "a signal stop must return the lifecycle lock"
        );
        let other = open_lifecycle_gate(&directory.0).unwrap();
        assert!(
            matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "no client may register while the resident flushes"
        );
    }

    #[test]
    fn failed_startup_wait_does_not_remove_the_owner_marker() {
        let directory = TempDir::new();
        let marker = directory.0.join("resident.starting");
        std::fs::write(&marker, "owner").unwrap();

        let result =
            wait_for_startup::<()>(&marker, &mut None, || None, 1, std::time::Duration::ZERO)
                .unwrap();

        assert!(result.is_none());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "owner");
    }

    #[test]
    fn stale_startup_marker_can_be_recovered_by_a_new_owner() {
        let directory = TempDir::new();
        let marker = directory.0.join("resident.starting");
        std::fs::write(&marker, "dead-process-token").unwrap();

        let claim = claim_startup(&marker).unwrap();

        assert!(claim.is_some(), "a stale marker must not block startup");
        assert_ne!(
            std::fs::read_to_string(marker).unwrap(),
            "dead-process-token",
            "the acquired startup owner should replace stale marker status"
        );
    }

    #[test]
    fn startup_lock_blocks_another_starter_until_the_owner_releases_it() {
        let directory = TempDir::new();
        let marker = directory.0.join("resident.starting");
        let first = claim_startup(&marker).unwrap().unwrap();

        assert!(claim_startup(&marker).unwrap().is_none());
        drop(first);
        assert!(claim_startup(&marker).unwrap().is_some());
    }

    #[test]
    fn concurrent_startup_claims_have_one_owner() {
        let directory = TempDir::new();
        let marker = Arc::new(directory.0.join("resident.starting"));
        let winners = Arc::new(Mutex::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let marker = Arc::clone(&marker);
                let winners = Arc::clone(&winners);
                std::thread::spawn(move || {
                    if let Some(_claim) = claim_startup(marker.as_ref()).unwrap() {
                        *winners.lock().unwrap() += 1;
                        std::thread::sleep(std::time::Duration::from_millis(30));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*winners.lock().unwrap(), 1);
    }

    #[test]
    fn interrupted_queue_claim_returns_uncertain_result_without_replaying_request() {
        let directory = TempDir::new();
        let (_, claimed, responses) = queue_dirs(&directory.0).unwrap();
        let id = "interrupted-write";
        let request = QueueRequest {
            id: id.to_owned(),
            path: "/memory/add".to_owned(),
            payload: serde_json::json!({"text": "may already have been written"}),
        };
        fs::write(
            claimed.join(format!("{id}.json")),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();

        recover_interrupted_claims(&directory.0).unwrap();

        assert!(!claimed.join(format!("{id}.json")).exists());
        let (pending, _, _) = queue_dirs(&directory.0).unwrap();
        assert!(!pending.join(format!("{id}.json")).exists());
        let response: QueueResponse =
            serde_json::from_slice(&fs::read(responses.join(format!("{id}.json"))).unwrap())
                .unwrap();
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE.as_u16());
        assert!(response.body["detail"]
            .as_str()
            .unwrap()
            .contains("outcome is unknown"));
    }

    #[test]
    fn expired_pending_and_orphan_response_files_are_removed_but_recent_files_remain() {
        let directory = TempDir::new();
        let (pending, _, responses) = queue_dirs(&directory.0).unwrap();
        let expired_pending = pending.join("expired.json");
        let recent_pending = pending.join("recent.json");
        let expired_response = responses.join("orphan.json");
        let recent_response = responses.join("active.json");
        for path in [
            &expired_pending,
            &recent_pending,
            &expired_response,
            &recent_response,
        ] {
            fs::write(path, b"stale queue artifact").unwrap();
        }
        let now = std::time::SystemTime::now();
        let old = now - QUEUE_ARTIFACT_RETENTION - std::time::Duration::from_secs(1);
        for path in [&expired_pending, &expired_response] {
            fs::File::open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }

        cleanup_expired_queue_files(&directory.0, now).unwrap();

        assert!(!expired_pending.exists());
        assert!(!expired_response.exists());
        assert!(recent_pending.exists());
        assert!(recent_response.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_file_queue_requests_are_claimed_once_and_get_their_own_responses() {
        let directory = TempDir::new();
        let handled = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/echo",
                post(
                    |State(handled): State<Arc<AtomicUsize>>,
                     axum::Json(payload): axum::Json<Value>| async move {
                        let sequence = handled.fetch_add(1, Ordering::SeqCst) + 1;
                        axum::Json(
                            serde_json::json!({"echo": payload["value"], "sequence": sequence}),
                        )
                    },
                ),
            )
            .with_state(handled.clone());

        let workers: Vec<_> = (0..2)
            .map(|_| {
                let app = app.clone();
                let root = directory.0.clone();
                let handled = handled.clone();
                tokio::spawn(async move {
                    // Match the client's 60-second wait, so a loaded machine
                    // never leaves requests with no worker to claim them.
                    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
                    while handled.load(Ordering::SeqCst) < 24
                        && tokio::time::Instant::now() < deadline
                    {
                        let _ = process_queue_once(&app, &root).await;
                        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                    }
                })
            })
            .collect();

        let clients: Vec<_> = (0..24)
            .map(|value| {
                let root = directory.0.clone();
                tokio::task::spawn_blocking(move || {
                    let response =
                        queue_post_json(&root, "/echo", &serde_json::json!({"value": value}))
                            .unwrap();
                    (value, response)
                })
            })
            .collect();
        for client in clients {
            let (expected, (status, response)) = client.await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert!(response["sequence"].as_u64().unwrap() >= 1);
            assert_eq!(response["echo"].as_u64().unwrap(), expected);
        }
        for worker in workers {
            worker.abort();
        }
        assert_eq!(handled.load(Ordering::SeqCst), 24);
    }

    #[tokio::test]
    async fn one_queue_scan_dispatches_multiple_requests_concurrently() {
        let directory = TempDir::new();
        let rendezvous = Arc::new(tokio::sync::Barrier::new(4));
        let app = Router::new()
            .route(
                "/parallel",
                post(
                    |State(rendezvous): State<Arc<tokio::sync::Barrier>>,
                     axum::Json(payload): axum::Json<Value>| async move {
                        rendezvous.wait().await;
                        axum::Json(payload)
                    },
                ),
            )
            .with_state(rendezvous);
        let (pending, _, _) = queue_dirs(&directory.0).unwrap();
        for index in 0..4 {
            let id = format!("parallel-{index}");
            let request = QueueRequest {
                id: id.clone(),
                path: "/parallel".into(),
                payload: serde_json::json!({"index": index}),
            };
            fs::write(
                pending.join(format!("{id}.json")),
                serde_json::to_vec(&request).unwrap(),
            )
            .unwrap();
        }

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            process_queue_once(&app, &directory.0),
        )
        .await
        .expect("queue requests should be dispatched concurrently")
        .unwrap();
        let (_, _, responses) = queue_dirs(&directory.0).unwrap();
        for index in 0..4 {
            let response: QueueResponse = serde_json::from_slice(
                &fs::read(responses.join(format!("parallel-{index}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(response.status, StatusCode::OK.as_u16());
            assert_eq!(response.body["index"], index);
        }
    }

    #[tokio::test]
    async fn queue_directory_notifications_wake_waiters() {
        let directory = TempDir::new();
        let (pending, _, _) = queue_dirs(&directory.0).unwrap();
        let wake = Arc::new(tokio::sync::Notify::new());
        let _watcher = watch_directory(&pending, wake.clone()).unwrap();
        let write_dir = pending.clone();
        tokio::task::spawn_blocking(move || {
            fs::write(write_dir.join("request.tmp"), b"request").unwrap();
            fs::rename(
                write_dir.join("request.tmp"),
                write_dir.join("request.json"),
            )
            .unwrap();
        })
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), wake.notified())
            .await
            .expect("filesystem change should wake the resident queue");
    }

    #[tokio::test]
    async fn loopback_http_listener_uses_the_same_router_contract() {
        let directory = TempDir::new();
        let identity = super::workspace_identity(&directory.0);
        let handled = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/health",
                get(move || {
                    let identity = identity.clone();
                    async move { axum::Json(serde_json::json!({"workspace_id": identity})) }
                }),
            )
            .route(
                "/echo",
                post(
                    |State(handled): State<Arc<AtomicUsize>>,
                     axum::Json(payload): axum::Json<Value>| async move {
                        handled.fetch_add(1, Ordering::SeqCst);
                        axum::Json(payload)
                    },
                ),
            )
            .with_state(handled.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                serve_stream(app.clone(), stream, true);
            }
        });
        let (status, result) = request_http(
            &bind,
            "/echo",
            serde_json::to_vec(&serde_json::json!({"value": "resident-http"})).unwrap(),
            &directory.0,
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["value"], "resident-http");
        assert_eq!(handled.load(Ordering::SeqCst), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn managed_shutdown_waits_for_an_in_flight_resident_http_request() {
        let directory = TempDir::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        drop(listener);

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let route_entered = entered.clone();
        let route_release = release.clone();
        let app = Router::new().route(
            "/slow",
            post(move || {
                let entered = route_entered.clone();
                let release = route_release.clone();
                async move {
                    entered.notify_one();
                    let _permit = release.acquire().await.unwrap();
                    axum::Json(serde_json::json!({"completed": true}))
                }
            }),
        );

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let root = directory.0.clone();
        let server_bind = bind.clone();
        let mut server = tokio::spawn(async move {
            serve(
                app,
                &root,
                async move {
                    let _ = shutdown_rx.await;
                    None
                },
                Some(&server_bind),
                false,
                None,
                None,
                None,
            )
            .await
        });

        let mut stream = None;
        for _ in 0..100 {
            match tokio::net::TcpStream::connect(&bind).await {
                Ok(connected) => {
                    stream = Some(connected);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        let stream = stream.expect("resident HTTP listener should start");
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = Request::builder()
            .method(hyper::Method::POST)
            .uri("/slow")
            .header(hyper::header::HOST, "resident.local")
            .body(Full::new(hyper::body::Bytes::new()))
            .unwrap();
        let request_task = tokio::spawn(async move { sender.send_request(request).await });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("HTTP handler should start");

        shutdown_tx.send(()).unwrap();
        let stayed_up_for_request = tokio::time::timeout(Duration::from_millis(100), &mut server)
            .await
            .is_err();
        release.add_permits(1);

        let response = tokio::time::timeout(Duration::from_secs(10), request_task)
            .await
            .expect("HTTP response should complete")
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            stayed_up_for_request,
            "resident shut down before its in-flight HTTP request completed"
        );
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn http_fallback_refuses_a_resident_from_another_workspace() {
        let directory = TempDir::new();
        let other_workspace_id = super::workspace_identity(&directory.0.join("other"));
        let handled = Arc::new(AtomicUsize::new(0));
        let app =
            Router::new()
                .route(
                    "/health",
                    get(move || {
                        let other_workspace_id = other_workspace_id.clone();
                        async move {
                            axum::Json(serde_json::json!({"workspace_id": other_workspace_id}))
                        }
                    }),
                )
                .route(
                    "/echo",
                    post(
                        |State(handled): State<Arc<AtomicUsize>>,
                         axum::Json(payload): axum::Json<Value>| async move {
                            handled.fetch_add(1, Ordering::SeqCst);
                            axum::Json(payload)
                        },
                    ),
                )
                .with_state(handled.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve_stream(app, stream, true);
        });

        let result = request_http(&bind, "/echo", Vec::new(), &directory.0).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("different workspace"));
        assert_eq!(handled.load(Ordering::SeqCst), 0);
        server.await.unwrap();
    }

    /// The socket bind a sandbox refuses.
    #[cfg(unix)]
    fn sandbox_denies_socket(_: &Path) -> std::io::Result<tokio::net::UnixListener> {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }

    /// A resident that no client could reach must fail before the owner lock.
    /// All three channels fail: the socket bind is refused as a sandbox
    /// refuses it, the configured HTTP port is taken (with automatic port
    /// selection off), and the queue folder cannot be made because a file
    /// sits at its path.
    #[cfg(unix)]
    #[tokio::test]
    async fn resident_with_no_usable_transport_fails_before_the_owner_lock() {
        use std::os::unix::fs::PermissionsExt;
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let runtime = root.join(".membrick/runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("requests"), b"").unwrap();
        // The /tmp meeting folder exists but is not private, so it is refused.
        let shared = SharedMeeting::of(&root);
        std::fs::create_dir_all(&shared.0).unwrap();
        std::fs::set_permissions(&shared.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = occupied.local_addr().unwrap().to_string();

        let result = bind_resident_transports_with(&root, Some(&bind), false, sandbox_denies_socket)
            .await
            .unwrap()
            .ensure_usable();

        let error = format!("{:#}", result.err().expect("no channel works"));
        assert!(error.contains("no usable resident transport"), "{error}");
        assert!(error.contains("IPC socket: permission denied"), "{error}");
        assert!(!error.contains("HTTP: not configured"), "HTTP was configured: {error}");
        assert!(error.contains("file queue:"), "{error}");
        assert!(error.contains("must be 700"), "{error}");
        assert!(
            !runtime.join("requests").is_dir(),
            "the queue folder must not exist"
        );
        assert!(
            !runtime.join("workspace-owner.lock").exists(),
            "the owner lock must not be touched"
        );
    }

    /// One working channel is enough to own the project.
    #[cfg(unix)]
    #[tokio::test]
    async fn resident_with_only_the_file_queue_is_usable() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();

        let transports = bind_resident_transports_with(&root, None, false, sandbox_denies_socket)
            .await
            .unwrap()
            .ensure_usable()
            .expect("the file queue is writable");

        assert!(transports.socket.is_none());
        assert!(transports.ipc_error.is_some());
        assert!(transports.queue_error.is_none());
    }

    /// The shared `/tmp` meeting folder of a test project, removed on drop
    /// because it lives outside the test's own temporary folder.
    #[cfg(unix)]
    struct SharedMeeting(PathBuf);

    #[cfg(unix)]
    impl SharedMeeting {
        fn of(root: &Path) -> Self {
            Self(rendezvous_dirs(root)[1].clone())
        }
    }

    #[cfg(unix)]
    impl Drop for SharedMeeting {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Clients try the project folder first, then a per-user, per-project
    /// folder in `/tmp`.
    #[cfg(unix)]
    #[test]
    fn meeting_folders_are_the_project_then_a_private_tmp_folder() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let dirs = rendezvous_dirs(&root);
        assert_eq!(dirs[0], root.join(".membrick/runtime"));
        let uid = unsafe { libc::geteuid() };
        assert_eq!(
            dirs[1],
            PathBuf::from(format!("/tmp/membrick-{uid}")).join(project_key(&root))
        );
        let other = TempDir::short();
        assert_ne!(
            project_key(&root),
            project_key(&other.0.canonicalize().unwrap()),
            "each project gets its own folder"
        );
    }

    /// A shared folder is used only when it is a real folder owned by this
    /// user with mode 700.
    #[cfg(unix)]
    #[test]
    fn shared_meeting_folder_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let directory = TempDir::short();
        let open = directory.0.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = format!("{:#}", verify_private_dir(&open).unwrap_err());
        assert!(error.contains("must be 700"), "{error}");

        let private = directory.0.join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        verify_private_dir(&private).unwrap();

        let link = directory.0.join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        let error = format!("{:#}", verify_private_dir(&link).unwrap_err());
        assert!(error.contains("not a real folder"), "{error}");
    }

    /// When the project's queue folder cannot be written, a client's request
    /// goes through the `/tmp` meeting folder, and the resident serving that
    /// folder answers it.
    #[cfg(unix)]
    #[tokio::test]
    async fn client_uses_the_tmp_queue_when_the_project_queue_is_blocked() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let shared = SharedMeeting::of(&root);
        let runtime = root.join(".membrick/runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        // A file where the queue folder must go: the project queue is blocked.
        std::fs::write(runtime.join("requests"), b"").unwrap();

        let app = Router::new().route(
            "/echo",
            post(|axum::Json(payload): axum::Json<Value>| async move { axum::Json(payload) }),
        );
        let (meetings, _) = usable_rendezvous_dirs(&root);
        assert_eq!(meetings, vec![runtime.clone(), shared.0.clone()]);
        let worker = tokio::spawn(async move {
            loop {
                let _ = process_queues_once(&app, &meetings).await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });

        let client_root = root.clone();
        let (status, body) = tokio::task::spawn_blocking(move || {
            queue_post_json(&client_root, "/echo", &serde_json::json!({"value": 7}))
        })
        .await
        .unwrap()
        .unwrap();
        worker.abort();

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["value"], 7);
        assert!(shared.0.join("requests/pending").is_dir());
        assert!(runtime.join("requests").is_file(), "project queue stayed blocked");
    }

    /// Without starting a resident, a client publishes only into a queue a
    /// running resident serves, so no request waits in a queue nobody reads.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_request_is_queued_only_where_a_resident_serves() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let _shared = SharedMeeting::of(&root);
        let project = project_rendezvous_dir(&root);
        queue_dirs_in(&runtime_dir(&root).unwrap()).unwrap();

        let refused = queue_post_json_to_served(&root, "/echo", &serde_json::json!({"value": 1}));
        assert!(
            matches!(refused, Err(ClientTransportError::BeforeDispatch(ref reason)) if reason.contains("no running resident")),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_dir(project.join("requests/pending")).unwrap().count(),
            0,
            "nothing was left in an unserved queue"
        );

        let served = hold_queue_served(&project).unwrap();
        assert!(queue_is_served(&project));
        let app = Router::new().route(
            "/echo",
            post(|axum::Json(payload): axum::Json<Value>| async move { axum::Json(payload) }),
        );
        let meetings = vec![project.clone()];
        let worker = tokio::spawn(async move {
            loop {
                let _ = process_queues_once(&app, &meetings).await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let client_root = root.clone();
        let (status, body) = tokio::task::spawn_blocking(move || {
            queue_post_json_to_served(&client_root, "/echo", &serde_json::json!({"value": 2}))
        })
        .await
        .unwrap()
        .unwrap();
        worker.abort();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["value"], 2);

        drop(served);
        // A child that another test is starting can hold a copy of the lock
        // between fork and exec, so the release may show a moment late.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while queue_is_served(&project) {
            assert!(
                std::time::Instant::now() < deadline,
                "the lock goes with the resident"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A resident serving only the `/tmp` folder is found by a client whose
    /// project queue is blocked.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_tmp_queue_is_used_when_the_project_queue_is_blocked() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let shared = SharedMeeting::of(&root);
        let runtime = root.join(".membrick/runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("requests"), b"").unwrap();
        let tmp = prepare_rendezvous_dir(&root, &shared.0).unwrap();
        let _served = hold_queue_served(&tmp).unwrap();

        let app = Router::new().route(
            "/echo",
            post(|axum::Json(payload): axum::Json<Value>| async move { axum::Json(payload) }),
        );
        let meetings = vec![tmp.clone()];
        let worker = tokio::spawn(async move {
            loop {
                let _ = process_queues_once(&app, &meetings).await;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let client_root = root.clone();
        let (status, body) = tokio::task::spawn_blocking(move || {
            queue_post_json_to_served(&client_root, "/echo", &serde_json::json!({"value": 3}))
        })
        .await
        .unwrap()
        .unwrap();
        worker.abort();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["value"], 3);
    }

    /// A project root the client transport accepts as installed.
    #[cfg(unix)]
    fn installed_project_root(root: &Path) {
        std::fs::create_dir_all(root.join(".membrick")).unwrap();
        std::fs::write(
            root.join(".membrick/server.toml"),
            format!("project_root = {:?}\n", root.display().to_string()),
        )
        .unwrap();
    }

    /// Hold the state a starting resident leaves behind: its queue already
    /// announced as served, the startup marker present with the startup
    /// lock held by the starter, and no resident record yet. Returns the
    /// served lock and the startup claim; dropping the served lock lets a
    /// real resident take the queue over.
    #[cfg(unix)]
    fn starting_resident_state(root: &Path) -> (std::fs::File, StartupClaim) {
        installed_project_root(root);
        let project = project_rendezvous_dir(root);
        queue_dirs_in(&runtime_dir(root).unwrap()).unwrap();
        let served = hold_queue_served(&project).unwrap();
        let claim = claim_startup(&starting_path(root).unwrap())
            .unwrap()
            .expect("the test starter owns startup");
        assert!(
            read_resident_record(root).is_err(),
            "no record while the resident is part-way up"
        );
        (served, claim)
    }

    /// Wait until a client request has registered its lease, so the request
    /// is known to be in flight rather than not yet scheduled.
    #[cfg(unix)]
    async fn wait_for_request_lease(root: &Path) {
        let leases = project_rendezvous_dir(root).join("provider-leases");
        for _ in 0..250 {
            if provider_lease_files(&leases).is_ok_and(|files| !files.is_empty()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("client request never registered its lease");
    }

    fn health_router() -> Router {
        Router::new().route(
            "/health",
            get(|| async { axum::Json(serde_json::json!({"status": "ok"})) }),
        )
    }

    /// Regression: a client whose first call lands while the resident is
    /// part-way up (queue served, marker present, no record) waits for
    /// startup and succeeds, instead of failing at once with the
    /// queue-only error. Covers the async path the MCP adapters use.
    #[cfg(unix)]
    #[tokio::test]
    async fn async_client_waits_out_a_starting_resident() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let _shared = SharedMeeting::of(&root);
        let (served, _claim) = starting_resident_state(&root);

        let client_root = root.clone();
        let client = tokio::spawn(async move {
            request_with_transport_async(
                &client_root,
                hyper::Method::GET,
                "/health",
                None,
                false,
                None,
            )
            .await
        });
        wait_for_request_lease(&root).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !client.is_finished(),
            "client must wait out startup, not fail against a starting resident"
        );

        // The resident finishes starting: record written, marker removed,
        // queue served by the resident itself.
        drop(served);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_root = root.clone();
        let server = tokio::spawn(async move {
            serve(
                health_router(),
                &server_root,
                async move {
                    let _ = shutdown_rx.await;
                    None
                },
                None,
                false,
                None,
                None,
                None,
            )
            .await
        });

        let (status, body, transport) = tokio::time::timeout(Duration::from_secs(10), client)
            .await
            .expect("client should succeed once the resident is up")
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(transport, "ipc");
        shutdown_tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    /// The same wait on the synchronous path the provider warm-up uses.
    #[cfg(unix)]
    #[tokio::test]
    async fn sync_client_waits_out_a_starting_resident() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let _shared = SharedMeeting::of(&root);
        let (served, _claim) = starting_resident_state(&root);

        let client_root = root.clone();
        let client = tokio::task::spawn_blocking(move || {
            request_with_transport_safe(
                &client_root,
                hyper::Method::GET,
                "/health",
                None,
                false,
                None,
            )
        });
        wait_for_request_lease(&root).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !client.is_finished(),
            "client must wait out startup, not fail against a starting resident"
        );

        drop(served);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_root = root.clone();
        let server = tokio::spawn(async move {
            serve(
                health_router(),
                &server_root,
                async move {
                    let _ = shutdown_rx.await;
                    None
                },
                None,
                false,
                None,
                None,
                None,
            )
            .await
        });

        let (status, body, transport) = tokio::time::timeout(Duration::from_secs(10), client)
            .await
            .expect("client should succeed once the resident is up")
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(transport, "ipc");
        shutdown_tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    /// Sandbox semantics stay: a resident that finished starting (record
    /// present, no marker) but cannot be reached by socket still fails a
    /// GET promptly with the queue-only error, not after a startup wait.
    #[cfg(unix)]
    #[tokio::test]
    async fn queue_only_resident_still_fails_get_promptly_after_startup() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let _shared = SharedMeeting::of(&root);
        installed_project_root(&root);
        let project = project_rendezvous_dir(&root);
        queue_dirs_in(&runtime_dir(&root).unwrap()).unwrap();
        let _served = hold_queue_served(&project).unwrap();
        write_resident_record(
            &root,
            &ResidentRecord {
                pid: std::process::id(),
                socket: project.join("missing.sock"),
            },
        )
        .unwrap();

        let started = std::time::Instant::now();
        let result = request_with_transport_async(
            &root,
            hyper::Method::GET,
            "/health",
            None,
            false,
            None,
        )
        .await;
        assert!(
            matches!(
                result,
                Err(ClientTransportError::ResidentUnavailable(ref reason))
                    if reason.contains("reachable only through its file queue")
            ),
            "{result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "queue-only error must be prompt, took {:?}",
            started.elapsed()
        );
    }

    /// When the project folder blocks leases, a client registers in the
    /// `/tmp` meeting folder, and the resident counts that lease before it
    /// stops for being idle.
    #[cfg(unix)]
    #[test]
    fn a_lease_in_the_tmp_folder_keeps_the_resident_alive() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let shared = SharedMeeting::of(&root);
        let runtime = root.join(".membrick/runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::write(runtime.join("provider-leases"), b"").unwrap();

        let lease = ProviderSessionLease::acquire(&root, "test").unwrap();
        assert_eq!(
            provider_lease_files(&shared.0.join("provider-leases"))
                .unwrap()
                .len(),
            1,
            "the lease is registered in the /tmp meeting folder"
        );
        let (meetings, _) = usable_rendezvous_dirs(&root);
        assert!(
            no_provider_sessions_in(&meetings).unwrap().is_none(),
            "a held lease in /tmp keeps the resident up"
        );
        drop(lease);
        // A child that another test is starting can hold a copy of the lease
        // lock between fork and exec, so the release may show a moment late.
        // The resident polls the same way.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while no_provider_sessions_in(&meetings).unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "the released lease still keeps the resident up"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A resident that loses the owner lock drops its transports before
    /// serving, and must leave no socket file behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_unserved_transports_removes_their_socket() {
        let directory = TempDir::short();
        let root = directory.0.canonicalize().unwrap();
        let transports = bind_resident_transports(&root, None, false)
            .await
            .unwrap()
            .ensure_usable()
            .unwrap();
        let endpoint = transports.endpoint.clone();
        assert!(endpoint.exists());
        assert!(
            read_resident_record(&root).is_err(),
            "only the owner records its socket"
        );
        drop(transports);
        assert!(!endpoint.exists());
    }

    /// A project root long enough, in non-English characters, that a socket
    /// inside its runtime directory would exceed the platform limit.
    #[cfg(unix)]
    fn long_non_english_root(directory: &TempDir) -> PathBuf {
        let root = directory
            .0
            .join("项目记忆项目记忆项目记忆")
            .join("メモリープロジェクトメモリー");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        assert!(
            root.join(".membrick/runtime/mb-99999.sock")
                .as_os_str()
                .len()
                > MAX_SOCKET_PATH,
            "the fixture must be too long for a socket in the project"
        );
        root
    }

    #[cfg(unix)]
    #[test]
    fn each_resident_gets_a_new_socket_that_fits_the_limit() {
        let directory = TempDir::short();
        let short = directory.0.join("short");
        std::fs::create_dir_all(&short).unwrap();
        let in_project = new_socket_path(&short).unwrap();
        assert_eq!(
            in_project.parent(),
            Some(short.join(".membrick/runtime").as_path())
        );
        assert_eq!(
            in_project.file_name().and_then(|name| name.to_str()),
            Some(format!("mb-{}.sock", std::process::id()).as_str())
        );

        let long = long_non_english_root(&directory);
        let relocated = new_socket_path(&long).unwrap();
        assert!(relocated.as_os_str().len() <= MAX_SOCKET_PATH);
        assert_eq!(relocated.parent(), Some(std::env::temp_dir().as_path()));

        // Relocated sockets share one directory, so two long projects served
        // by the same process must still get different socket files.
        let other_directory = TempDir::short();
        let other_long = long_non_english_root(&other_directory);
        let other_relocated = new_socket_path(&other_long).unwrap();
        assert!(other_relocated.as_os_str().len() <= MAX_SOCKET_PATH);
        assert_eq!(other_relocated.parent(), relocated.parent());
        assert_ne!(other_relocated, relocated);
    }

    #[test]
    fn a_resident_removes_only_its_own_record() {
        let directory = TempDir::new();
        let own = ResidentRecord {
            pid: std::process::id(),
            socket: directory.0.join("own.sock"),
        };
        write_resident_record(&directory.0, &own).unwrap();
        assert_eq!(read_resident_record(&directory.0).unwrap(), own);
        #[cfg(unix)]
        assert_eq!(socket_path(&directory.0).unwrap(), own.socket);
        remove_resident_record(&directory.0);
        assert!(read_resident_record(&directory.0).is_err());

        let successor = ResidentRecord {
            pid: std::process::id().wrapping_add(1),
            socket: directory.0.join("successor.sock"),
        };
        write_resident_record(&directory.0, &successor).unwrap();
        remove_resident_record(&directory.0);
        assert_eq!(read_resident_record(&directory.0).unwrap(), successor);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_resident_on_a_long_non_english_root_is_reachable_over_ipc() {
        let directory = TempDir::new();
        let root = long_non_english_root(&directory);
        let app = Router::new().route(
            "/echo",
            post(|axum::Json(payload): axum::Json<Value>| async move { axum::Json(payload) }),
        );
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server_root = root.clone();
        let server = tokio::spawn(async move {
            serve(
                app,
                &server_root,
                async move {
                    let _ = stopped.await;
                    None
                },
                None,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        });
        let mut socket = None;
        for _ in 0..200 {
            if let Ok(path) = socket_path(&root) {
                socket = Some(path);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let socket = socket.expect("the resident records its socket once it listens");
        assert!(socket.as_os_str().len() <= MAX_SOCKET_PATH);

        let (status, body) = request(
            &root,
            "/echo",
            serde_json::to_vec(&serde_json::json!({"value": "长路径"})).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["value"], "长路径");

        stop.send(()).unwrap();
        server.await.unwrap();
        assert!(!socket.exists(), "shutdown removes the socket");
        assert!(read_resident_record(&root).is_err(), "and the record");
    }
}

#[cfg(test)]
mod resident_http_port_tests {
    use super::{
        bind_resident_http, managed_resident_stops_when_idle, resident_record_path,
        resident_url_for_dispatcher, serve, valid_heartbeat_interval_ms, ServiceRegistration,
    };
    use axum::http::StatusCode;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "membrick-resident-http-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            super::remove_shared_meetings_for_test(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_projects_claim_distinct_http_ports_and_persist_them() {
        let directory = TempDir::new();
        let first_settings = directory.0.join("first/.membrick/server.toml");
        let second_settings = directory.0.join("second/.membrick/server.toml");
        fs::create_dir_all(first_settings.parent().unwrap()).unwrap();
        fs::create_dir_all(second_settings.parent().unwrap()).unwrap();

        let (port, blocker) = (8465..=9999)
            .find_map(|port| {
                std::net::TcpListener::bind(("127.0.0.1", port))
                    .ok()
                    .map(|listener| (port, listener))
            })
            .expect("test port range should have a free port");
        let config = format!("resident_http_bind = \"127.0.0.1:{port}\"\n");
        fs::write(&first_settings, &config).unwrap();
        fs::write(&second_settings, &config).unwrap();

        let bind = format!("127.0.0.1:{port}");
        let (first, second) = tokio::join!(
            bind_resident_http(&bind, true, Some(&first_settings)),
            bind_resident_http(&bind, true, Some(&second_settings))
        );
        let first = first.unwrap();
        let second = second.unwrap();
        let first_addr = first.local_addr().unwrap();
        let second_addr = second.local_addr().unwrap();
        assert_ne!(first_addr, second_addr);

        for (settings_path, address) in [
            (&first_settings, first_addr),
            (&second_settings, second_addr),
        ] {
            let parsed: toml::Value = fs::read_to_string(settings_path).unwrap().parse().unwrap();
            let expected_bind = address.to_string();
            let expected_dashboard = format!("http://{address}/dashboard");
            assert_eq!(
                parsed["resident_http_bind"].as_str(),
                Some(expected_bind.as_str())
            );
            assert_eq!(
                parsed["dashboard_url"].as_str(),
                Some(expected_dashboard.as_str())
            );
        }
        drop((first, second, blocker));
    }

    #[test]
    fn workspace_identity_is_stable_and_project_specific() {
        let first = Path::new("/tmp/membrick-project-a");
        let second = Path::new("/tmp/membrick-project-b");
        assert_eq!(
            super::workspace_identity(first),
            super::workspace_identity(first)
        );
        assert_ne!(
            super::workspace_identity(first),
            super::workspace_identity(second)
        );
    }

    #[tokio::test]
    async fn ipv6_dispatcher_url_preserves_listener_family_and_brackets() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let advertised = resident_url_for_dispatcher(address, "http://[::1]:8080")
            .await
            .unwrap();
        assert_eq!(advertised, format!("http://[::1]:{}", address.port()));
    }

    #[tokio::test]
    async fn loopback_listener_cannot_register_to_a_remote_dispatcher() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let error =
            resident_url_for_dispatcher(listener.local_addr().unwrap(), "http://192.0.2.1:8080")
                .await
                .unwrap_err();
        assert!(error.to_string().contains("loopback-only"));
    }

    #[cfg(unix)]
    #[test]
    fn heartbeat_interval_bounds_and_managed_registration_lifetime_are_explicit() {
        assert!(!valid_heartbeat_interval_ms(999));
        assert!(valid_heartbeat_interval_ms(1_000));
        assert!(valid_heartbeat_interval_ms(10_000));
        assert!(!valid_heartbeat_interval_ms(10_001));

        assert!(managed_resident_stops_when_idle(true, false));
        assert!(!managed_resident_stops_when_idle(true, true));
        assert!(!managed_resident_stops_when_idle(false, false));
    }

    #[tokio::test]
    async fn address_selection_refreshes_when_dispatcher_route_changes() {
        let bind_addr = "0.0.0.0:8465".parse().unwrap();
        let local = resident_url_for_dispatcher(bind_addr, "http://127.0.0.1:8080")
            .await
            .unwrap();
        let remote = resident_url_for_dispatcher(bind_addr, "http://192.0.2.1:8080")
            .await
            .unwrap();
        assert_ne!(local, remote);
        assert!(local.starts_with("http://127.0.0.1:"));
        assert!(remote.starts_with("http://"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dns_failure_does_not_prevent_resident_ipc_startup() {
        let root = TempDir::new();
        let app = axum::Router::new();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let resident_root = root.0.clone();
        let resident = tokio::spawn(async move {
            serve(
                app,
                &resident_root,
                async move {
                    let _ = stopped.await;
                    None
                },
                Some("127.0.0.1:0"),
                false,
                None,
                None,
                Some(ServiceRegistration {
                    dispatcher_url: "http://missing-dispatcher.invalid:8080".into(),
                    token: "shared-secret".into(),
                    heartbeat_interval_ms: 1_000,
                }),
            )
            .await
        });

        let record_path = resident_record_path(&root.0);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !record_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("local IPC should start while dispatcher DNS fails");
        stop.send(()).unwrap();
        resident.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resident_records_its_socket_before_announcing_its_queue() {
        let root = TempDir::new();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let resident_root = root.0.clone();
        // A client that sees a served queue without a socket record gives up
        // on the socket, so that state must never be visible.
        let watched_root = root.0.clone();
        let watcher = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !super::resident_serves_a_queue(&watched_root) {
                assert!(std::time::Instant::now() < deadline, "queue never served");
                std::thread::yield_now();
            }
            resident_record_path(&watched_root).exists()
        });
        let resident = tokio::spawn(async move {
            serve(
                axum::Router::new(),
                &resident_root,
                async move {
                    let _ = stopped.await;
                    None
                },
                None,
                false,
                None,
                None,
                None,
            )
            .await
        });
        assert!(
            watcher.await.unwrap(),
            "the queue was announced before the socket was recorded"
        );
        stop.send(()).unwrap();
        resident.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resident_ipc_starts_while_http_port_is_occupied_and_registers_after_recovery() {
        use axum::{routing::post, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = TempDir::new();
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let resident_bind = blocker.local_addr().unwrap().to_string();
        let dispatcher_blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dispatcher_addr = dispatcher_blocker.local_addr().unwrap();
        let heartbeats = Arc::new(AtomicUsize::new(0));
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let resident_root = root.0.clone();
        let resident = tokio::spawn(async move {
            serve(
                Router::new(),
                &resident_root,
                async move {
                    let _ = stopped.await;
                    None
                },
                Some(&resident_bind),
                false,
                None,
                None,
                Some(ServiceRegistration {
                    dispatcher_url: format!("http://{dispatcher_addr}"),
                    token: "shared-secret".into(),
                    heartbeat_interval_ms: 1_000,
                }),
            )
            .await
        });

        let record_path = resident_record_path(&root.0);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !record_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("local IPC should start while HTTP binding fails");
        drop((blocker, dispatcher_blocker));
        // As with file locks, a child that another test is starting can hold a
        // copy of the dropped socket for a moment.
        let dispatcher_listener = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match tokio::net::TcpListener::bind(dispatcher_addr).await {
                    Ok(listener) => break listener,
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(error) => panic!("cannot bind {dispatcher_addr}: {error}"),
                }
            }
        })
        .await
        .expect("the released dispatcher port should become free");
        let heartbeat_count = heartbeats.clone();
        let dispatcher = tokio::spawn(async move {
            axum::serve(
                dispatcher_listener,
                Router::new().route(
                    "/api/worker/heartbeat",
                    post(move |headers: axum::http::HeaderMap| {
                        let heartbeat_count = heartbeat_count.clone();
                        async move {
                            assert_eq!(
                                headers
                                    .get("x-service-token")
                                    .and_then(|value| value.to_str().ok()),
                                Some("shared-secret")
                            );
                            heartbeat_count.fetch_add(1, Ordering::SeqCst);
                            StatusCode::OK
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        tokio::time::timeout(Duration::from_secs(6), async {
            while heartbeats.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("registration should recover and heartbeat again without local clients");

        stop.send(()).unwrap();
        resident.await.unwrap().unwrap();
        dispatcher.abort();
    }
}
