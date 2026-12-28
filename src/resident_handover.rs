//! A newer Membrick takes over from an older resident.
//!
//! A resident lives as long as a client is connected, so it can outlast an
//! upgrade. The first time a Membrick process talks to a resident it compares
//! versions, and asks an older one to finish its work and stop. The request
//! that follows then starts a resident of the newer version. An older
//! Membrick never replaces a newer resident.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

pub(crate) const HANDOVER_PATH: &str = "/resident/handover";

/// How long one question to a resident may take.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for a resident that agreed to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// A process that keeps meeting older residents, for example because its own
/// program was replaced by an older one, stops asking after this many.
const MAX_HANDOVERS: usize = 3;

static ACCEPTS_HANDOVER: AtomicBool = AtomicBool::new(false);
static STOP: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Let newer clients stop this process. Only a resident that clients start
/// again on demand may allow it.
pub(crate) fn allow_handover() {
    ACCEPTS_HANDOVER.store(true, Ordering::Release);
}

/// Completes when a newer client asked this resident to stop.
pub(crate) async fn handover_requested() {
    STOP.notified().await;
}

/// Agree to stop for a client of `version`, or refuse.
pub(crate) fn accept_handover(version: &str) -> bool {
    let accepted =
        ACCEPTS_HANDOVER.load(Ordering::Acquire) && is_newer(version, env!("CARGO_PKG_VERSION"));
    if accepted {
        tracing::info!("Membrick {version} takes over; shutting down");
        STOP.notify_one();
    }
    accepted
}

fn is_newer(version: &str, than: &str) -> bool {
    match (
        semver::Version::parse(version),
        semver::Version::parse(than),
    ) {
        (Ok(version), Ok(than)) => version > than,
        _ => false,
    }
}

/// Stop the project's resident if it is older than this process. Call this
/// before registering a request lease: a stopping resident holds the
/// lifecycle lock until it has exited, so registering then waits for it.
///
/// Only the Membrick CLI does this, and only when it would start the next
/// resident itself. Another program could find an older CLI on PATH and stop
/// its resident again and again.
pub(crate) fn hand_over_older_resident(root: &Path, resident_executable: Option<&Path>) {
    let Some(own) = crate::resident_executable::running_cli() else {
        return;
    };
    if resident_executable.is_none_or(|executable| executable == own) {
        hand_over(root, env!("CARGO_PKG_VERSION"));
    }
}

fn hand_over(root: &Path, version: &str) {
    /// The resident this process compared versions with last.
    static CHECKED: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    static HANDOVERS: AtomicUsize = AtomicUsize::new(0);

    // Without an endpoint there is no resident to replace.
    let Ok(resident) = endpoint(root) else {
        return;
    };
    let mut checked = CHECKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Each resident has its own socket on Unix. A Windows pipe keeps its name,
    // so look again after a while.
    if checked.as_ref().is_some_and(|(name, at)| {
        *name == resident && (cfg!(unix) || at.elapsed() < Duration::from_secs(60))
    }) {
        return;
    }
    let Some(running) = resident_version(root) else {
        return;
    };
    *checked = Some((resident, Instant::now()));
    if !is_newer(version, &running) || HANDOVERS.fetch_add(1, Ordering::Relaxed) >= MAX_HANDOVERS {
        return;
    }
    if !ask_to_stop(root, version) {
        tracing::debug!("the resident of Membrick {running} keeps running");
        return;
    }
    tracing::info!("replacing the resident of Membrick {running} with {version}");
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !resident_version(root).is_some_and(|running| is_newer(version, &running)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    tracing::warn!("the resident of Membrick {running} is still stopping");
}

/// Ask over the local socket only. A client that cannot reach it is sandboxed
/// and leaves the resident alone.
fn ask(
    root: &Path,
    method: hyper::Method,
    path: &str,
    payload: &Value,
) -> Option<(StatusCode, Value)> {
    let body = serde_json::to_vec(payload).ok()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(async {
            tokio::time::timeout(
                ANSWER_TIMEOUT,
                request_socket_for_memory_client(root, path, body, method, false),
            )
            .await
        })
        .ok()?
        .ok()
}

fn resident_version(root: &Path) -> Option<String> {
    let (status, health) = ask(root, hyper::Method::GET, "/health", &Value::Null)?;
    if !status.is_success() {
        return None;
    }
    Some(health.get("version")?.as_str()?.to_owned())
}

fn ask_to_stop(root: &Path, version: &str) -> bool {
    let payload = serde_json::json!({ "version": version });
    match ask(root, hyper::Method::POST, HANDOVER_PATH, &payload) {
        Some((status, _)) if status.is_success() => true,
        // Residents before 0.15.0 do not know the request.
        Some((StatusCode::NOT_FOUND, _)) => signal_managed_resident(root),
        _ => false,
    }
}

/// Send the normal stop signal to a resident that Membrick started itself. A
/// server the user runs is never touched.
#[cfg(unix)]
fn signal_managed_resident(root: &Path) -> bool {
    let Some(pid) = read_resident_record(root)
        .ok()
        .and_then(|record| i32::try_from(record.pid).ok())
        .filter(|pid| *pid > 1)
    else {
        return false;
    };
    let managed = std::process::Command::new("/bin/ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| {
            let command = String::from_utf8_lossy(&output.stdout);
            command.contains("--resident-server") && command.contains("--managed-resident")
        });
    managed && unsafe { libc::kill(pid, libc::SIGTERM) } == 0
}

/// Windows has no stop signal, so an old resident there ends with its clients.
#[cfg(windows)]
fn signal_managed_resident(_root: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use std::sync::Arc;

    #[test]
    fn only_a_newer_version_takes_over() {
        assert!(is_newer("0.15.0", "0.14.1"));
        assert!(is_newer("0.15.0", "0.9.9"));
        assert!(!is_newer("0.15.0", "0.15.0"));
        assert!(!is_newer("0.14.1", "0.15.0"));
        assert!(!is_newer("next", "0.14.1"));
        assert!(!is_newer("0.15.0", ""));
        // A server that was not started on demand never agrees.
        assert!(!accept_handover("999.0.0"));
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_is_not_a_managed_resident_gets_no_signal() {
        let root = std::env::temp_dir().join(format!("membrick-signal-{}", std::process::id()));
        write_resident_record(
            &root,
            &ResidentRecord {
                pid: std::process::id(),
                socket: root.join("none.sock"),
            },
        )
        .unwrap();
        assert!(!signal_managed_resident(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Serve `version` until a handover request that it `agrees` to. Returns
    /// how often it was asked, and whether it still runs.
    #[cfg(unix)]
    async fn meet_resident(name: &str, version: &'static str, agrees: bool) -> (usize, bool) {
        let root =
            std::env::temp_dir().join(format!("membrick-handover-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(tokio::sync::Notify::new());
        let (count, stopper) = (asked.clone(), stop.clone());
        let app = Router::new()
            .route(
                "/health",
                get(move || async move { axum::Json(serde_json::json!({ "version": version })) }),
            )
            .route(
                HANDOVER_PATH,
                post(move || async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    if !agrees {
                        return StatusCode::CONFLICT;
                    }
                    stopper.notify_one();
                    StatusCode::OK
                }),
            );
        let serve_root = root.clone();
        let server = tokio::spawn(async move {
            let shutdown = async move {
                stop.notified().await;
                None
            };
            serve(app, &serve_root, shutdown, None, false, None, None, None).await
        });
        while read_resident_record(&root).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let client_root = root.clone();
        tokio::task::spawn_blocking(move || {
            hand_over(&client_root, "0.15.0");
            // The same resident is not asked twice.
            hand_over(&client_root, "0.15.0");
        })
        .await
        .unwrap();
        // One that agreed gets time to finish; the others would never stop.
        let wait = Duration::from_millis(if agrees && version < "0.15.0" {
            10_000
        } else {
            200
        });
        let mut server = server;
        let running = tokio::time::timeout(wait, &mut server).await.is_err();
        server.abort();
        let _ = std::fs::remove_dir_all(&root);
        (asked.load(Ordering::SeqCst), running)
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_older_resident_stops_and_others_stay() {
        assert_eq!(meet_resident("older", "0.14.9", true).await, (1, false));
        assert_eq!(meet_resident("refuses", "0.14.9", false).await, (1, true));
        assert_eq!(meet_resident("same", "0.15.0", true).await, (0, true));
        assert_eq!(meet_resident("newer", "0.16.0", true).await, (0, true));
    }
}
