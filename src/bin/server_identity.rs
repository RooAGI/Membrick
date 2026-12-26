//! Signed identity passes: who is asking, for which team, and what they may do.
//!
//! A sign-in service issues the pass and keeps the private key. Membrick only
//! holds public keys, so it can check a pass but never make one. Each team has
//! its own store and its own copy of the routes, so a handler that serves one
//! team holds no reference to another team's memories.

use super::*;
use jsonwebtoken::{jwk, Algorithm};
use std::sync::Mutex;
use tower::Service;

/// Longest life a pass may have. A pass cannot be revoked, only outlived.
const MAX_PASS_SECONDS: u64 = 60 * 60;
const CLOCK_SKEW_SECONDS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    #[default]
    Member,
    Admin,
}

#[derive(Debug, Deserialize)]
struct PassClaims {
    sub: String,
    team: String,
    #[serde(default)]
    role: Role,
    iat: u64,
    exp: u64,
}

/// A checked pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pass {
    user_id: String,
    team: String,
    role: Role,
}

struct PublicKey {
    id: Option<String>,
    algorithm: Algorithm,
    key: DecodingKey,
}

struct LoadedKeys {
    modified: Option<SystemTime>,
    keys: Arc<Vec<PublicKey>>,
}

pub(super) struct Identity {
    issuer: String,
    audience: String,
    jwks_file: PathBuf,
    keys: Mutex<LoadedKeys>,
    /// One set of routes per open team, each bound to that team's store.
    teams: tokio::sync::Mutex<HashMap<String, Router>>,
}

/// Memory routes that act only as the signed-in user. Everything that is not
/// listed here is closed to users, so a new route starts closed.
pub(super) fn is_user_memory_path(path: &str) -> bool {
    matches!(
        path,
        "/add"
            | "/add/batch"
            | "/flush"
            | "/search"
            | "/search/review"
            | "/delete"
            | "/supersede"
            | "/expire"
            | "/v1/memories"
            | "/provider-memory/add/batch"
            | "/provider-memory/search"
    ) || path.starts_with("/v1/memories/")
}

/// Routes a role may use in its own team.
fn role_may_use_path(role: Role, path: &str) -> bool {
    is_user_memory_path(path)
        || path == MCP_TOOLS_CALL_PATH
        || (role == Role::Admin && matches!(path, "/api/memories" | "/api/memories/review"))
}

/// Agent tools a role may call. The rest read or write files on the server,
/// change its settings, or update it.
pub(super) fn role_may_call_tool(role: Role, tool: &str) -> bool {
    matches!(
        tool,
        "search" | "get_memory" | "list_memories" | "add_memory"
    ) || (role == Role::Admin && tool == "delete_memory")
}

/// A team name becomes a folder name, so allow nothing a path could interpret.
fn is_team_name(team: &str) -> bool {
    (1..=64).contains(&team.len())
        && team
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !team.starts_with('-')
}

fn create_private_folder(folder: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn read_keys(path: &std::path::Path) -> anyhow::Result<LoadedKeys> {
    let modified = std::fs::metadata(path)
        .and_then(|file| file.modified())
        .ok();
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read identity keys {}", path.display()))?;
    let set: jwk::JwkSet = serde_json::from_str(&raw)
        .with_context(|| format!("{} is not a JSON Web Key Set", path.display()))?;
    anyhow::ensure!(!set.keys.is_empty(), "{} has no keys", path.display());
    let keys = set
        .keys
        .iter()
        .map(|jwk| {
            // The algorithm follows from the key, never from the pass.
            let algorithm = match &jwk.algorithm {
                jwk::AlgorithmParameters::RSA(_) => Algorithm::RS256,
                jwk::AlgorithmParameters::EllipticCurve(key)
                    if key.curve == jwk::EllipticCurve::P256 =>
                {
                    Algorithm::ES256
                }
                jwk::AlgorithmParameters::OctetKeyPair(key)
                    if key.curve == jwk::EllipticCurve::Ed25519 =>
                {
                    Algorithm::EdDSA
                }
                _ => anyhow::bail!(
                    "{}: identity keys must be RSA, EC P-256 or Ed25519 public keys",
                    path.display()
                ),
            };
            Ok(PublicKey {
                id: jwk.common.key_id.clone(),
                algorithm,
                key: DecodingKey::from_jwk(jwk)?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(
        keys.len() == 1 || keys.iter().all(|key| key.id.is_some()),
        "{}: every key needs a `kid` when there is more than one",
        path.display()
    );
    Ok(LoadedKeys {
        modified,
        keys: Arc::new(keys),
    })
}

impl Identity {
    pub(super) fn load(
        settings: crate::server_configuration::IdentityConfiguration,
    ) -> anyhow::Result<Self> {
        for (name, value) in [
            ("issuer", &settings.issuer),
            ("audience", &settings.audience),
        ] {
            anyhow::ensure!(!value.trim().is_empty(), "[identity] needs `{name}`");
        }
        Ok(Self {
            keys: Mutex::new(read_keys(&settings.jwks_file)?),
            issuer: settings.issuer,
            audience: settings.audience,
            jwks_file: settings.jwks_file,
            teams: tokio::sync::Mutex::default(),
        })
    }

    /// The current keys, read again when the file changes so keys can be
    /// rotated without a restart. A broken file keeps the last good keys.
    fn current_keys(&self) -> Arc<Vec<PublicKey>> {
        let mut loaded = self
            .keys
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let modified = std::fs::metadata(&self.jwks_file)
            .and_then(|file| file.modified())
            .ok();
        if modified != loaded.modified {
            match read_keys(&self.jwks_file) {
                Ok(fresh) => *loaded = fresh,
                Err(error) => {
                    tracing::error!("keeping the previous identity keys: {error:#}");
                    loaded.modified = modified;
                }
            }
        }
        Arc::clone(&loaded.keys)
    }

    fn check(&self, token: &str) -> Option<Pass> {
        let header = jsonwebtoken::decode_header(token).ok()?;
        let keys = self.current_keys();
        let key = match &header.kid {
            Some(id) => keys.iter().find(|key| key.id.as_ref() == Some(id))?,
            None if keys.len() == 1 => &keys[0],
            None => return None,
        };
        let mut validation = Validation::new(key.algorithm);
        validation.leeway = CLOCK_SKEW_SECONDS;
        validation.validate_nbf = true;
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let claims = decode::<PassClaims>(token, &key.key, &validation)
            .ok()?
            .claims;
        let now = now_unix_ms() / 1000;
        let short_lived = claims.iat <= now + CLOCK_SKEW_SECONDS
            && claims
                .exp
                .checked_sub(claims.iat)
                .is_some_and(|life| life <= MAX_PASS_SECONDS);
        // Memories shared through agent tools belong to a reserved user.
        let real_user = !claims.sub.trim().is_empty() && claims.sub != crate::MCP_MEMORY_USER_ID;
        (short_lived && real_user && is_team_name(&claims.team)).then_some(Pass {
            user_id: claims.sub,
            team: claims.team,
            role: claims.role,
        })
    }

    /// Answer a request that carries a pass, inside the pass's team.
    pub(super) async fn serve(
        &self,
        state: &AppState,
        mut request: Request<Body>,
    ) -> axum::response::Response {
        let pass = request
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .and_then(|token| self.check(token));
        let Some(pass) = pass else {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail":"unauthorized"})),
            )
                .into_response();
        };
        if !role_may_use_path(pass.role, request.uri().path()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"detail":"this route is not available to your role"})),
            )
                .into_response();
        }
        let mut routes = match self.team_routes(state, &pass.team).await {
            Ok(routes) => routes,
            Err(error) => return error.into_response(),
        };
        // Routing starts over in the team's routes. Path values matched on the
        // way here would be counted twice.
        request.extensions_mut().clear();
        request.extensions_mut().insert(AuthContext {
            user_id: pass.user_id,
            team_role: Some(pass.role),
        });
        match routes.call(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }

    async fn team_routes(
        &self,
        state: &AppState,
        team: &str,
    ) -> Result<Router, WorkspaceResolveError> {
        if let Some(routes) = self.teams.lock().await.get(team) {
            return Ok(routes.clone());
        }
        let folder = state
            .project_root
            .join(".membrick")
            .join("teams")
            .join(team);
        create_private_folder(&folder).map_err(|error| {
            tracing::error!("could not create the store of team {team}: {error:#}");
            WorkspaceResolveError::Initialization
        })?;
        // A link here could point one team at another team's store.
        let root =
            std::fs::canonicalize(&folder).map_err(|_| WorkspaceResolveError::InvalidRoot)?;
        if root != folder {
            tracing::error!("refusing the store of team {team}: its path goes through a link");
            return Err(WorkspaceResolveError::NotAllowed);
        }
        let runtime = state.workspace_registry.open(root.clone()).await?;
        let registry = WorkspaceRegistry::new(
            state.workspace_registry.options.clone(),
            state.workspace_registry.schedule,
            HashSet::from([root.clone()]),
            1,
        );
        registry.register_primary(runtime.clone());
        let routes = routes(AppState {
            service: runtime.service.clone(),
            writer_gate: runtime.writer_gate.clone(),
            staged_writer: Some(runtime.staged_writer.clone()),
            token: None,
            jwt_secret: None,
            identity: None,
            tenant_id: None,
            telemetry: OperationalTelemetry::new(),
            search_history: Arc::clone(&state.search_history),
            project_root: root,
            workspace_index_root: runtime.workspace_index_root.clone(),
            workspace_watcher: None,
            workspace_registry: Arc::new(registry),
        });
        Ok(self
            .teams
            .lock()
            .await
            .entry(team.to_string())
            .or_insert(routes)
            .clone())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::security_test_root;
    use super::*;
    use crate::server_configuration::IdentityConfiguration;
    use tower::ServiceExt;

    // Throwaway Ed25519 pairs made for these tests.
    const KEY_A: (&str, &str) = (
        "302e020100300506032b6570042204206c3dce24be0a11957f8d500184763f7d6c133801ee9fd75a2a22feb611133bc5",
        "L4XbOQvAorKDxxyVIIeCLI_DMlj81ocxnT7jXl0bZQo",
    );
    const KEY_B: (&str, &str) = (
        "302e020100300506032b657004220420cb6e9ffd6c3927ae63bcd6358fe000fed4e40fb93f04e265bf9d1de9ef5dd942",
        "9vuLUfwDA5ITrT56GQDEY_qpdjYrJmLeLrfxgSB98a0",
    );

    fn key_set(keys: &[(&str, &str)]) -> String {
        let keys = keys
            .iter()
            .map(|(id, x)| json!({"kty":"OKP", "crv":"Ed25519", "kid":id, "x":x}))
            .collect::<Vec<_>>();
        json!({ "keys": keys }).to_string()
    }

    fn sign(private: &str, kid: Option<&str>, claims: &Value) -> String {
        let der = (0..private.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&private[at..at + 2], 16).unwrap())
            .collect::<Vec<_>>();
        let mut header = jsonwebtoken::Header::new(Algorithm::EdDSA);
        header.kid = kid.map(str::to_string);
        jsonwebtoken::encode(
            &header,
            claims,
            &jsonwebtoken::EncodingKey::from_ed_der(&der),
        )
        .unwrap()
    }

    fn claims(user: &str, team: &str, role: &str) -> Value {
        let now = now_unix_ms() / 1000;
        json!({"iss":"https://login.example", "aud":"membrick", "sub":user, "team":team,
               "role":role, "iat":now, "exp":now + 600})
    }

    fn pass(user: &str, team: &str, role: &str) -> String {
        sign(KEY_A.0, Some("a"), &claims(user, team, role))
    }

    fn identity(root: &std::path::Path) -> Identity {
        let jwks_file = root.join("keys.json");
        std::fs::write(&jwks_file, key_set(&[("a", KEY_A.1)])).unwrap();
        Identity::load(IdentityConfiguration {
            issuer: "https://login.example".into(),
            audience: "membrick".into(),
            jwks_file,
        })
        .unwrap()
    }

    fn app(root: &std::path::Path) -> Router {
        let mut state = super::super::tests::security_test_state(root);
        state.jwt_secret = None;
        state.token = Some("operator-token".into());
        state.identity = Some(Arc::new(identity(root)));
        app_router(state)
    }

    async fn send(
        app: &Router,
        token: &str,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, String) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(if body.is_null() {
                        Body::empty()
                    } else {
                        Body::from(body.to_string())
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY_BYTES)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn tool(app: &Router, token: &str, tool: &str, arguments: Value) -> (StatusCode, String) {
        send(
            app,
            token,
            "POST",
            MCP_TOOLS_CALL_PATH,
            json!({"provider":"claude", "tool":tool, "arguments":arguments}),
        )
        .await
    }

    #[test]
    fn only_a_current_pass_from_the_issuer_is_accepted() {
        let root = security_test_root();
        let identity = identity(&root);
        let good = claims("alice", "red", "member");
        let checked = identity.check(&sign(KEY_A.0, Some("a"), &good)).unwrap();
        assert_eq!(checked.user_id, "alice");
        assert_eq!(checked.team, "red");
        assert_eq!(checked.role, Role::Member);
        // One key needs no `kid`.
        assert!(identity.check(&sign(KEY_A.0, None, &good)).is_some());

        let now = now_unix_ms() / 1000;
        for (name, value) in [
            ("iss", json!("https://evil.example")),
            ("iss", Value::Null),
            ("aud", json!("another-service")),
            ("aud", Value::Null),
            ("sub", json!(" ")),
            ("sub", json!(crate::MCP_MEMORY_USER_ID)),
            ("sub", Value::Null),
            ("team", json!("../blue")),
            ("team", json!("Blue")),
            ("team", json!("")),
            ("team", Value::Null),
            ("role", json!("owner")),
            ("iat", Value::Null),
            ("iat", json!(now + 3600)),
            ("nbf", json!(now + 3600)),
            ("exp", Value::Null),
            ("exp", json!(now - 120)),
            ("exp", json!(now + 7200)),
        ] {
            let mut bad = good.clone();
            if value.is_null() {
                bad.as_object_mut().unwrap().remove(name);
            } else {
                bad[name] = value.clone();
            }
            assert!(
                identity.check(&sign(KEY_A.0, Some("a"), &bad)).is_none(),
                "accepted {name} = {value}"
            );
        }
        assert!(identity.check(&sign(KEY_B.0, Some("a"), &good)).is_none());
        assert!(identity.check(&sign(KEY_A.0, Some("b"), &good)).is_none());
        // The public key must not work as a shared secret.
        let mut header = jsonwebtoken::Header::new(Algorithm::HS256);
        header.kid = Some("a".into());
        let confused = jsonwebtoken::encode(
            &header,
            &good,
            &jsonwebtoken::EncodingKey::from_secret(KEY_A.1.as_bytes()),
        )
        .unwrap();
        assert!(identity.check(&confused).is_none());
        // {"alg":"none"} with the good claims and no signature.
        let signed = sign(KEY_A.0, Some("a"), &good);
        let body = signed.split('.').nth(1).unwrap();
        assert!(identity
            .check(&format!("eyJhbGciOiJub25lIn0.{body}."))
            .is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn keys_rotate_without_a_restart_and_survive_a_broken_file() {
        let root = security_test_root();
        let identity = identity(&root);
        let good = claims("alice", "red", "member");
        let write = |text: String, age: u64| {
            let path = root.join("keys.json");
            std::fs::write(&path, text).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(age))
                .unwrap();
        };
        write("not json".into(), 10);
        assert!(identity.check(&sign(KEY_A.0, Some("a"), &good)).is_some());
        write(key_set(&[("b", KEY_B.1)]), 20);
        assert!(identity.check(&sign(KEY_B.0, Some("b"), &good)).is_some());
        assert!(identity.check(&sign(KEY_A.0, Some("a"), &good)).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn shared_secrets_and_unnamed_keys_are_not_identity_keys() {
        let root = security_test_root();
        let path = root.join("keys.json");
        for keys in [
            json!({"keys":[]}),
            json!({"keys":[{"kty":"oct", "k":"c2VjcmV0"}]}),
            json!({"keys":[{"kty":"OKP","crv":"Ed25519","x":KEY_A.1},
                           {"kty":"OKP","crv":"Ed25519","kid":"b","x":KEY_B.1}]}),
        ] {
            std::fs::write(&path, keys.to_string()).unwrap();
            assert!(read_keys(&path).is_err(), "{keys}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Reads the route tables, so a route added later is covered too.
    #[tokio::test]
    async fn every_route_needs_a_pass_and_is_closed_to_users_unless_listed() {
        let root = security_test_root();
        let app = app(&root);
        let mut paths = std::collections::BTreeSet::new();
        for source in [
            include_str!("server_operations_routes.rs"),
            include_str!("server_dashboard_routes.rs"),
            include_str!("server_extension_events.rs"),
            include_str!("server_memory_routes.rs"),
            include_str!("server_provider_routes.rs"),
        ] {
            for registration in source.split(".route(").skip(1) {
                let path = registration.trim_start();
                paths.insert(match path.strip_prefix('"') {
                    Some(path) => path.split('"').next().unwrap().replace(':', ""),
                    None if path.starts_with("MCP_TOOLS_CALL_PATH") => MCP_TOOLS_CALL_PATH.into(),
                    None if path.starts_with("MCP_DOCUMENTS_UPSERT_PATH") => {
                        MCP_DOCUMENTS_UPSERT_PATH.into()
                    }
                    None => panic!("unknown route: {}", path.lines().next().unwrap()),
                });
            }
        }
        assert!(paths.len() > 40, "found only {} routes", paths.len());
        for path in ["/api/boards", "/api/not-a-route", "/not-a-route"] {
            paths.insert(path.into());
        }
        let member = pass("alice", "red", "member");
        let admin = pass("root", "red", "admin");
        let public =
            |path: &str| path == "/" || path == "/health" || path.starts_with("/dashboard");
        let mut open_to_members = Vec::new();
        for path in &paths {
            if public(path) {
                continue;
            }
            let (status, _) = send(&app, "nonsense", "GET", path, Value::Null).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} without a pass");
            let (status, _) = send(&app, &member, "GET", path, Value::Null).await;
            let member_refused = status == StatusCode::FORBIDDEN;
            // `/v1/memories` refuses a request that names no user.
            if !member_refused || is_user_memory_path(path) {
                open_to_members.push(path.as_str());
            }
            let (status, _) = send(&app, &admin, "GET", path, Value::Null).await;
            if path.starts_with("/api/memories") {
                assert_ne!(status, StatusCode::FORBIDDEN, "{path} for an admin");
            } else if !open_to_members.contains(&path.as_str()) {
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} for an admin");
            }
        }
        assert_eq!(
            open_to_members,
            [
                "/add",
                "/add/batch",
                "/delete",
                "/expire",
                "/flush",
                "/provider-memory/add/batch",
                "/provider-memory/mcp/tools/call",
                "/provider-memory/search",
                "/search",
                "/search/review",
                "/supersede",
                "/v1/memories",
                "/v1/memories/memory_id",
                "/v1/memories/refresh",
                "/v1/memories/search",
                "/v1/memories/search/review",
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn teams_cannot_reach_each_other_or_the_servers_own_project() {
        let root = security_test_root();
        let app = app(&root);
        let (alice, bob) = (
            pass("alice", "red", "member"),
            pass("alice", "blue", "admin"),
        );

        let (status, body) = tool(
            &app,
            &alice,
            "add_memory",
            json!({"content":"The red launch code is zebracorn.", "request_id":"r1",
                   "session_id":"s1", "filters":{"recorded_by":"mallory"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(
            &app,
            &alice,
            "POST",
            "/v1/memories?wait_for_visibility=true",
            json!({"user_id":"alice", "request_id":"p1", "session_id":"s1",
                   "messages":[{"role":"user", "content":"My zebracorn note is private."}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let shared = crate::memory_api::memory_document_id("mcp", "r1", 0);
        let personal = crate::memory_api::memory_document_id("alice", "p1", 0);

        // Alice finds hers, recorded under her own name.
        let (_, found) = tool(&app, &alice, "search", json!({"query":"zebracorn"})).await;
        assert!(found.contains("launch code"), "{found}");
        let (_, found) = tool(&app, &alice, "get_memory", json!({"memory_id":shared})).await;
        assert!(
            found.contains("alice") && !found.contains("mallory"),
            "{found}"
        );

        // The same user name in another team is another person. Every read and
        // write that could carry the word back is tried.
        let red_store = root.join(".membrick").join("teams").join("red");
        let search = json!({"user_id":"alice", "query":"zebracorn", "top_k":10,
                            "workspace":red_store});
        for (method, uri, body) in [
            (
                "GET",
                "/v1/memories?user_id=alice&include_inactive=true".into(),
                Value::Null,
            ),
            (
                "GET",
                format!("/v1/memories/{personal}?user_id=alice"),
                Value::Null,
            ),
            ("GET", "/api/memories?q=zebracorn".into(), Value::Null),
            ("POST", "/search".into(), search.clone()),
            ("POST", "/v1/memories/search".into(), search.clone()),
            ("POST", "/provider-memory/search".into(), search.clone()),
            (
                "DELETE",
                format!("/v1/memories/{personal}?user_id=alice"),
                Value::Null,
            ),
        ] {
            // The same read must work for its owner, or refusing it to the
            // other team proves nothing.
            if method != "DELETE" && !uri.starts_with("/api/") {
                let (status, own) = send(&app, &alice, method, &uri, body.clone()).await;
                assert_eq!(status, StatusCode::OK, "{uri}: {own}");
                assert!(own.contains("note is private"), "{uri}: {own}");
            }
            let (status, body) = send(&app, &bob, method, &uri, body).await;
            assert!(
                [StatusCode::OK, StatusCode::NOT_FOUND].contains(&status),
                "{uri}: {status} {body}"
            );
            assert!(
                !body.contains("note is private") && !body.contains("launch code"),
                "{uri}: {body}"
            );
        }
        for (name, arguments) in [
            ("search", json!({"query":"zebracorn"})),
            ("list_memories", json!({})),
            ("get_memory", json!({"memory_id":shared})),
            ("delete_memory", json!({"memory_id":shared})),
        ] {
            let (_, body) = send(
                &app,
                &bob,
                "POST",
                MCP_TOOLS_CALL_PATH,
                json!({"provider":"claude", "tool":name, "arguments":arguments,
                       "user_id":"alice", "workspace":red_store}),
            )
            .await;
            assert!(!body.contains("launch code"), "{name}: {body}");
        }
        // Neither does the operator's own project hold it.
        let (status, body) =
            send(&app, "operator-token", "GET", "/api/memories", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("zebracorn"), "{body}");
        // The other team's deletes changed nothing.
        let (_, found) = tool(&app, &alice, "get_memory", json!({"memory_id":shared})).await;
        assert!(found.contains("launch code"), "{found}");
        let (status, body) = send(
            &app,
            &alice,
            "GET",
            &format!("/v1/memories/{personal}?user_id=alice"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn agent_tools_share_team_memories_but_not_personal_ones() {
        let root = security_test_root();
        let app = app(&root);
        let (alice, carol) = (
            pass("alice", "red", "member"),
            pass("carol", "red", "member"),
        );
        tool(
            &app,
            &alice,
            "add_memory",
            json!({"content":"Deploys of quuxly happen on Tuesday.", "request_id":"r1", "session_id":"s1"}),
        )
        .await;
        let (status, _) = send(
            &app,
            &alice,
            "POST",
            "/v1/memories?wait_for_visibility=true",
            json!({"user_id":"alice", "request_id":"p1", "session_id":"s1",
                   "messages":[{"role":"user", "content":"I dislike quuxly deploys, says my diary."}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for (name, arguments) in [
            (
                "search",
                json!({"query":"quuxly deploys diary", "top_k":20}),
            ),
            (
                "search",
                json!({"query":"quuxly deploys diary", "filters":{"memory_user_id":"alice"}}),
            ),
            ("list_memories", json!({"limit":100})),
        ] {
            let (_, body) = tool(&app, &carol, name, arguments.clone()).await;
            assert!(!body.contains("my diary"), "{name} {arguments}: {body}");
        }
        let (_, body) = tool(&app, &carol, "search", json!({"query":"quuxly deploys"})).await;
        assert!(body.contains("Tuesday"), "{body}");
        let (_, body) = tool(&app, &carol, "list_memories", json!({})).await;
        assert!(body.contains("Tuesday"), "{body}");
        let (status, _) = send(
            &app,
            &carol,
            "GET",
            "/v1/memories?user_id=alice",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn roles_limit_tools_and_review() {
        let root = security_test_root();
        let app = app(&root);
        let (member, admin) = (pass("alice", "red", "member"), pass("root", "red", "admin"));
        for name in [
            "import_pack",
            "export_pack",
            "enrich_doc",
            "recall_search",
            "review_search",
            "search_feedback",
            "info",
            "made_up",
        ] {
            for token in [&member, &admin] {
                let (status, _) = tool(&app, token, name, json!({})).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{name}");
            }
        }
        tool(
            &app,
            &member,
            "add_memory",
            json!({"content":"Port is 8080.", "request_id":"r1", "session_id":"s1"}),
        )
        .await;
        let id = crate::memory_api::memory_document_id("mcp", "r1", 0);
        let (status, _) = tool(&app, &member, "delete_memory", json!({"memory_id":id})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, &member, "GET", "/api/memories", Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(&app, &admin, "GET", "/api/memories", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("8080"), "{body}");
        let (_, body) = tool(&app, &admin, "delete_memory", json!({"memory_id":id})).await;
        assert!(body.contains("true"), "{body}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_team_folder_is_refused() {
        let root = security_test_root();
        let app = app(&root);
        let teams = root.join(".membrick").join("teams");
        std::fs::create_dir_all(teams.join("red")).unwrap();
        std::os::unix::fs::symlink(teams.join("red"), teams.join("blue")).unwrap();
        let (status, _) = tool(
            &app,
            &pass("eve", "blue", "admin"),
            "list_memories",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(root);
    }
}
