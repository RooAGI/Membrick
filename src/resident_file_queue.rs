use super::*;

#[derive(Serialize, Deserialize)]
pub(crate) struct QueueRequest {
    pub(crate) id: String,
    pub(crate) path: String,
    pub(crate) payload: Value,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct QueueResponse {
    pub(crate) status: u16,
    pub(crate) body: Value,
}

pub(crate) const QUEUE_ARTIFACT_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

/// The queue folders in the project's own meeting folder.
#[cfg(test)]
pub(crate) fn queue_dirs(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    queue_dirs_in(&project_rendezvous_dir(root))
}

/// The queue folders inside one meeting folder (see `resident_rendezvous`).
pub(crate) fn queue_dirs_in(meeting: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let base = meeting.join("requests");
    let pending = base.join("pending");
    let claimed = base.join("claimed");
    let responses = base.join("responses");
    for directory in [&pending, &claimed, &responses] {
        fs::create_dir_all(directory)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Only fix permissions that differ. Setting them changes the folder,
        // and the resident's watcher on `pending` would wake and scan again.
        for directory in [&base, &pending, &claimed, &responses] {
            if fs::metadata(directory)?.permissions().mode() & 0o777 != 0o700 {
                fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    Ok((pending, claimed, responses))
}

/// Recover claims left by a resident that exited unexpectedly. The request
/// might already have mutated MemoryService before the crash, so never replay
/// it. Return an explicit uncertain result to a still-waiting client instead.
#[cfg(test)]
pub(crate) fn recover_interrupted_claims(root: &Path) -> Result<usize> {
    recover_interrupted_claims_in(&project_rendezvous_dir(root))
}

/// [`recover_interrupted_claims`] for one meeting folder. Call it only while
/// holding the project owner lock.
pub(crate) fn recover_interrupted_claims_in(meeting: &Path) -> Result<usize> {
    let (_, claimed, responses) = queue_dirs_in(meeting)?;
    let mut recovered = 0;
    for entry in fs::read_dir(&claimed)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let request = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<QueueRequest>(&bytes).ok());
        if let Some(request) = request {
            if path.file_stem().and_then(|value| value.to_str()) != Some(request.id.as_str()) {
                tracing::warn!(
                    "removing abandoned queue claim with mismatched id {}",
                    path.display()
                );
                fs::remove_file(path)?;
                recovered += 1;
                continue;
            }
            let response_path = responses.join(format!("{}.json", request.id));
            if !response_path.exists() {
                let response = QueueResponse {
                    status: StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                    body: serde_json::json!({
                        "detail": "resident stopped while processing this request; outcome is unknown and the request was not replayed"
                    }),
                };
                let temporary = responses.join(format!("{}.recovery.tmp", request.id));
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&temporary)?;
                file.write_all(&serde_json::to_vec(&response)?)?;
                fs::rename(temporary, response_path)?;
            }
        } else {
            tracing::warn!(
                "removing malformed abandoned queue claim {}",
                path.display()
            );
        }
        fs::remove_file(path)?;
        recovered += 1;
    }
    Ok(recovered)
}

/// Remove old pending work, orphaned responses, and incomplete temporary
/// files. Claimed requests are handled separately at resident startup, when
/// the workspace owner lock proves the previous resident is gone.
#[cfg(test)]
pub(crate) fn cleanup_expired_queue_files(
    root: &Path,
    now: std::time::SystemTime,
) -> Result<usize> {
    cleanup_expired_queue_files_in(&project_rendezvous_dir(root), now)
}

/// [`cleanup_expired_queue_files`] for one meeting folder.
pub(crate) fn cleanup_expired_queue_files_in(
    meeting: &Path,
    now: std::time::SystemTime,
) -> Result<usize> {
    let (pending, claimed, responses) = queue_dirs_in(meeting)?;
    let mut removed = 0;
    for directory in [&pending, &claimed, &responses] {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let extension = path.extension().and_then(|value| value.to_str());
            if extension != Some("json") && extension != Some("tmp") {
                continue;
            }
            if directory == &claimed && extension == Some("json") {
                continue;
            }
            let modified = match entry.metadata()?.modified() {
                Ok(modified) => modified,
                Err(_) => continue,
            };
            if now.duration_since(modified).unwrap_or_default() >= QUEUE_ARTIFACT_RETENTION {
                fs::remove_file(path)?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

pub(crate) fn watch_directory(
    directory: &Path,
    wake: std::sync::Arc<tokio::sync::Notify>,
) -> Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok() {
            wake.notify_one();
        }
    })?;
    watcher.watch(directory, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

pub(crate) fn queue_post_json(
    root: &Path,
    path: &str,
    payload: &Value,
) -> Result<(StatusCode, Value)> {
    let mut published = false;
    queue_post_json_impl(root, path, payload, &mut published)
}

pub(crate) fn queue_post_json_classified(
    root: &Path,
    path: &str,
    payload: &Value,
) -> std::result::Result<(StatusCode, Value), ClientTransportError> {
    let mut published = false;
    let result = queue_post_json_impl(root, path, payload, &mut published);
    result.map_err(|error| {
        if published {
            ClientTransportError::Uncertain(error.to_string())
        } else {
            ClientTransportError::BeforeDispatch(error.to_string())
        }
    })
}

/// The lock a resident holds on each queue it serves, for its whole life.
fn served_lock_path(meeting: &Path) -> PathBuf {
    meeting.join("requests").join("served.lock")
}

/// Mark `meeting`'s queue as served by this resident until the returned file
/// is dropped. The OS releases the lock if the resident crashes.
pub(crate) fn hold_queue_served(meeting: &Path) -> Result<fs::File> {
    queue_dirs_in(meeting)?;
    let path = served_lock_path(meeting);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    // A client checks with a brief shared lock; wait it out.
    file.lock()
        .with_context(|| format!("cannot lock {}", path.display()))?;
    Ok(file)
}

/// Whether a running resident serves `meeting`'s queue right now. Opens the
/// lock read-only, so it works where the folder can be read but not changed.
pub(crate) fn queue_is_served(meeting: &Path) -> bool {
    let Ok(file) = fs::File::open(served_lock_path(meeting)) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
}

/// Whether a running resident serves any of the project's queues. Such a
/// resident owns the project, so starting another could only fail.
pub(crate) fn resident_serves_a_queue(root: &Path) -> bool {
    rendezvous_dirs(root).iter().any(|meeting| queue_is_served(meeting))
}

pub(crate) const SERVED_ONLY_BY_QUEUE: &str =
    "a running resident owns this project but is reachable only through its file queue, which serves POST requests only";

/// Publish through a meeting folder that a running resident serves now,
/// without starting a resident. A request is never left in a queue that no
/// resident is serving, where it could run long after its caller gave up.
pub(crate) fn queue_post_json_to_served(
    root: &Path,
    path: &str,
    payload: &Value,
) -> std::result::Result<(StatusCode, Value), ClientTransportError> {
    let mut skipped = Vec::new();
    for meeting in rendezvous_dirs(root) {
        if !queue_is_served(&meeting) {
            continue;
        }
        if meeting != project_rendezvous_dir(root) {
            #[cfg(unix)]
            if let Err(error) = meeting
                .parent()
                .map_or(Ok(()), verify_private_dir)
                .and_then(|()| verify_private_dir(&meeting))
            {
                skipped.push(format!("{}: {error:#}", meeting.display()));
                continue;
            }
        }
        let mut published = false;
        match queue_post_json_in(&meeting, path, payload, &mut published) {
            Ok(response) => return Ok(response),
            Err(error) if published => {
                return Err(ClientTransportError::Uncertain(error.to_string()))
            }
            Err(error) => skipped.push(format!("{}: {error:#}", meeting.display())),
        }
    }
    Err(ClientTransportError::BeforeDispatch(if skipped.is_empty() {
        "no running resident serves a file queue".to_owned()
    } else {
        format!("no served file queue accepted the request: {}", skipped.join("; "))
    }))
}

/// Publish through the first meeting folder that accepts the request. A
/// folder that fails before the request is published is skipped; once it is
/// published, its result is final and no other folder is tried.
pub(crate) fn queue_post_json_impl(
    root: &Path,
    path: &str,
    payload: &Value,
    published: &mut bool,
) -> Result<(StatusCode, Value)> {
    let mut skipped = Vec::new();
    for dir in rendezvous_dirs(root) {
        // Prepare each folder only when reached, so one outside the project
        // is created only after an earlier folder failed.
        let meeting = match prepare_rendezvous_dir(root, &dir) {
            Ok(meeting) => meeting,
            Err(error) => {
                skipped.push(format!("{}: {error:#}", dir.display()));
                continue;
            }
        };
        match queue_post_json_in(&meeting, path, payload, published) {
            Ok(response) => return Ok(response),
            Err(error) if *published => return Err(error),
            Err(error) => skipped.push(format!("{}: {error:#}", meeting.display())),
        }
    }
    anyhow::bail!("no writable file queue: {}", skipped.join("; "))
}

fn queue_post_json_in(
    meeting: &Path,
    path: &str,
    payload: &Value,
    published: &mut bool,
) -> Result<(StatusCode, Value)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let (pending, _, responses) = queue_dirs_in(meeting)?;
    let (events_tx, events_rx) = std::sync::mpsc::channel();
    let mut response_watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            if event.is_ok() {
                let _ = events_tx.send(());
            }
        })
        .ok();
    if response_watcher.as_mut().is_some_and(|watcher| {
        watcher
            .watch(&responses, RecursiveMode::NonRecursive)
            .is_err()
    }) {
        response_watcher = None;
    }
    let id = format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    );
    let request = QueueRequest {
        id: id.clone(),
        path: path.to_owned(),
        payload: payload.clone(),
    };
    let temporary = pending.join(format!("{id}.tmp"));
    let target = pending.join(format!("{id}.json"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(&request)?)?;
    fs::rename(temporary, target)?;
    *published = true;

    let response = responses.join(format!("{id}.json"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        match fs::read(&response) {
            Ok(bytes) => {
                let value: QueueResponse = serde_json::from_slice(&bytes)?;
                let _ = fs::remove_file(response);
                let status =
                    StatusCode::from_u16(value.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                return Ok((status, value.body));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if response_watcher.is_some() {
                    let _ = events_rx.recv_timeout(std::time::Duration::from_millis(250));
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("resident file-queue request timed out; outcome may be unknown")
}

/// Serve the project's own queue folder.
#[cfg(test)]
pub(crate) async fn process_queue_once(router: &Router, root: &Path) -> Result<()> {
    process_queues_once(router, &[project_rendezvous_dir(root)]).await
}

/// Serve every meeting folder's queue once.
pub(crate) async fn process_queues_once(router: &Router, meetings: &[PathBuf]) -> Result<()> {
    const MAX_IN_FLIGHT: usize = 32;
    let meetings = meetings.to_vec();
    let claims = tokio::task::spawn_blocking(move || -> Result<Vec<(PathBuf, PathBuf)>> {
        let mut claims = Vec::new();
        let mut first_error = None;
        for meeting in &meetings {
            if claims.len() >= MAX_IN_FLIGHT {
                break;
            }
            match claim_pending_requests_in(meeting, MAX_IN_FLIGHT - claims.len()) {
                Ok(mut batch) => claims.append(&mut batch),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) if claims.is_empty() => Err(error),
            _ => Ok(claims),
        }
    })
    .await??;
    let mut tasks = tokio::task::JoinSet::new();
    for (claim, responses) in claims {
        let router = router.clone();
        tasks.spawn(async move {
            if let Err(error) = process_claimed_request(router, claim.clone(), responses).await {
                tracing::warn!("resident file-queue request failed: {error:#}");
            }
            let claim_to_remove = claim;
            let _ = tokio::task::spawn_blocking(move || fs::remove_file(claim_to_remove)).await;
        });
    }
    while tasks.join_next().await.is_some() {}
    Ok(())
}

/// Atomically claim a bounded batch. Filesystem enumeration, rename, and file
/// reads stay off the resident's async executor threads.
pub(crate) fn claim_pending_requests_in(
    meeting: &Path,
    limit: usize,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let (pending, claimed, responses) = queue_dirs_in(meeting)?;
    let mut entries = fs::read_dir(&pending)?
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    let mut claims = Vec::with_capacity(limit.min(entries.len()));
    for entry in entries.into_iter().take(limit) {
        let source = entry.path();
        let claim = claimed.join(entry.file_name());
        // Atomic rename gives exactly one resident worker ownership of a
        // request, even if multiple workers are accidentally started.
        if fs::rename(&source, &claim).is_ok() {
            claims.push((claim, responses.clone()));
        }
    }
    Ok(claims)
}

pub(crate) async fn process_claimed_request(
    router: Router,
    claim: PathBuf,
    responses: PathBuf,
) -> Result<()> {
    let claim_for_read = claim.clone();
    let request: QueueRequest = tokio::task::spawn_blocking(move || {
        serde_json::from_slice(&fs::read(claim_for_read)?).map_err(anyhow::Error::from)
    })
    .await??;
    anyhow::ensure!(
        request.path.starts_with('/') && !request.path.starts_with("//"),
        "invalid queued route"
    );
    let mut http_request = Request::post(&request.path)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&request.payload)?))?;
    http_request.extensions_mut().insert(LocalIpcRequest);
    let response = router
        .oneshot(http_request)
        .await
        .unwrap_or_else(|never| match never {});
    let status = response.status();
    let bytes = response.into_body().collect().await?.to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| serde_json::json!({"detail": error.to_string()}));
    let output = QueueResponse {
        status: status.as_u16(),
        body,
    };
    let response_path = responses.join(format!("{}.json", request.id));
    let temporary = responses.join(format!("{}.tmp", request.id));
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(&output)?)?;
        fs::rename(temporary, response_path)?;
        Ok(())
    })
    .await??;
    Ok(())
}
