//! Git-backed persistence for bot runtime state.
//!
//! Implements the repository convention documented in `AGENTS.md`
//! ("State Persistence via Git"): bot state is one JSON document on a
//! dedicated long-lived branch (by default `delivery-state`), written only
//! through append checkpoint commits against the GitHub Contents API. The
//! state branch history is the run audit log; the branch is never merged
//! into `main` and never protected.
//!
//! Enable with the `state` cargo feature (`--features state`). The default
//! build does not compile this module and pulls none of its dependencies,
//! so bots without persisted state stay credential-free and dependency-light.
//!
//! Limits and caller requirements:
//! - One document within the Contents API size limits (~1 MB); larger state
//!   needs the Git data API instead.
//! - A workflow that writes state must run with `permissions: contents:
//!   write` and pass `GITHUB_TOKEN` to the process.
//! - The token is read from `GITHUB_TOKEN` and never printed; [`Token`]
//!   redacts itself in `Debug` output.
//!
//! After a deliberate state reset, provision the branch with
//! [`StateStore::ensure_branch`] and checkpoint the initial document
//! `{"version":1}` (see [`INITIAL_STATE`]).

// The module ships a ready-to-use persistence API for derived bots; the
// placeholder `main` does not call it yet, so unused public items are
// expected until a bot wires the store in.
#![allow(dead_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::env;
use std::fmt;
use std::sync::Arc;

/// Message of every checkpoint commit; the stable string keeps the state
/// branch history filterable as an audit log.
pub const CHECKPOINT_MESSAGE: &str = "Checkpoint delivery progress";
/// Branch that holds the state document by default.
pub const DEFAULT_STATE_BRANCH: &str = "delivery-state";
/// Path of the state document inside the state branch by default.
pub const DEFAULT_STATE_PATH: &str = "state.json";
/// Content recommended for a freshly provisioned state document.
pub const INITIAL_STATE: &str = "{\"version\":1}";
/// Total read-apply-checkpoint attempts in [`StateStore::update`] before a
/// conflict is reported.
pub const DEFAULT_UPDATE_ATTEMPTS: usize = 5;

const API_BASE: &str = "https://api.github.com";
const API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = concat!(
    env!("CARGO_PKG_NAME"),
    "-state-store/",
    env!("CARGO_PKG_VERSION")
);

/// HTTP verb the transport must issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Put,
    Post,
}

/// Raw response returned by [`HttpTransport`].
pub struct TransportResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Minimal blocking HTTP surface. Production uses [`UreqTransport`]; tests
/// inject scripted transports, so no test touches the network or credentials.
pub trait HttpTransport: Send + Sync {
    fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&'static str, String)],
        body: Option<&[u8]>,
    ) -> Result<TransportResponse, String>;
}

/// GitHub token. `Debug` redacts the value so accidental logging cannot leak
/// credentials.
pub struct Token(String);

impl Token {
    pub fn new(value: impl Into<String>) -> Self {
        Token(value.into())
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(REDACTED)")
    }
}

/// Blob SHA of the state document; the optimistic-concurrency token used for
/// compare-and-swap checkpoints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub file_sha: String,
}

/// Result of one checkpoint commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub commit_sha: String,
    pub file_sha: String,
}

/// Errors surfaced by the state store.
#[derive(Debug)]
pub enum StateError {
    /// Missing or malformed configuration (environment or constructor args).
    Config(String),
    /// Transport-level failure (DNS, TLS, connection).
    Transport(String),
    /// GitHub API answered with an unexpected status.
    Status { status: u16, context: String },
    /// The document moved on every attempt of [`StateStore::update`].
    Conflict { attempts: usize },
    /// The state branch does not exist; provision it with `ensure_branch`.
    BranchMissing { branch: String },
    /// A response body did not have the expected JSON shape.
    Response { context: String, detail: String },
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::Config(detail) => write!(f, "state store configuration error: {detail}"),
            StateError::Transport(detail) => write!(f, "state store transport error: {detail}"),
            StateError::Status { status, context } => {
                write!(f, "state store got HTTP {status} for {context}")
            }
            StateError::Conflict { attempts } => write!(
                f,
                "state document changed on all {attempts} attempts; gave up to avoid clobbering"
            ),
            StateError::BranchMissing { branch } => {
                write!(f, "state branch '{branch}' is missing; provision it first")
            }
            StateError::Response { context, detail } => {
                write!(f, "unexpected {context} response: {detail}")
            }
        }
    }
}

impl std::error::Error for StateError {}

/// Percent-encode everything outside the RFC 3986 unreserved set so branches
/// such as `feature/x` survive in URLs and query values.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Blocking production transport: `ureq` with rustls backed by ring, with
/// HTTP error statuses returned as responses so the store can react to
/// 404/409 itself.
pub struct UreqTransport {
    agent: ureq::Agent,
}

/// ring keeps the dependency tree free of aws-lc-rs (and its cmake build
/// dependency); post-quantum key exchange is deliberately out of scope for
/// this template, so the deprecated ring provider is still the right choice.
#[allow(deprecated)]
fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl UreqTransport {
    pub fn new() -> Self {
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(ring_crypto_provider())
            .build();
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .tls_config(tls)
            .build();
        Self {
            agent: config.new_agent(),
        }
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransport for UreqTransport {
    fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&'static str, String)],
        body: Option<&[u8]>,
    ) -> Result<TransportResponse, String> {
        // ureq's typestate separates bodyless (GET) and body-carrying
        // (PUT/POST) request builders, so the dispatch happens per verb.
        let mut response = match method {
            Method::Get => {
                let mut request = self.agent.get(url);
                for (name, value) in headers {
                    request = request.header(*name, value.as_str());
                }
                request.call().map_err(|e| e.to_string())?
            }
            Method::Put | Method::Post => {
                let Some(bytes) = body else {
                    return Err(format!("{method:?} request to {url} requires a body"));
                };
                let mut request = match method {
                    Method::Put => self.agent.put(url),
                    _ => self.agent.post(url),
                };
                for (name, value) in headers {
                    request = request.header(*name, value.as_str());
                }
                request.send(bytes).map_err(|e| e.to_string())?
            }
        };
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_vec()
            .map_err(|e| e.to_string())?;
        Ok(TransportResponse { status, body })
    }
}

/// Store of one JSON document on the state branch.
pub struct StateStore<T: HttpTransport> {
    repo: String,
    branch: String,
    path: String,
    token: Token,
    http: T,
}

impl<T: HttpTransport> fmt::Debug for StateStore<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateStore")
            .field("repo", &self.repo)
            .field("branch", &self.branch)
            .field("path", &self.path)
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

impl StateStore<UreqTransport> {
    /// Build the default store from the environment (GitHub Actions or a
    /// local shell): `GITHUB_REPOSITORY` (`owner/name`), `GITHUB_TOKEN`,
    /// optional `STATE_BRANCH` and `STATE_PATH`.
    pub fn from_env() -> Result<Self, StateError> {
        let repo = env::var("GITHUB_REPOSITORY")
            .map_err(|_| StateError::Config("GITHUB_REPOSITORY is not set".to_owned()))?;
        let token = env::var("GITHUB_TOKEN")
            .map_err(|_| StateError::Config("GITHUB_TOKEN is not set".to_owned()))?;
        let branch = env::var("STATE_BRANCH").unwrap_or_else(|_| DEFAULT_STATE_BRANCH.to_owned());
        let path = env::var("STATE_PATH").unwrap_or_else(|_| DEFAULT_STATE_PATH.to_owned());
        StateStore::new(
            repo,
            branch,
            path,
            Token::new(token),
            UreqTransport::default(),
        )
    }
}

impl<T: HttpTransport> StateStore<T> {
    /// Validate arguments and assemble a store around an explicit transport.
    pub fn new(
        repo: String,
        branch: String,
        path: String,
        token: Token,
        http: T,
    ) -> Result<Self, StateError> {
        if repo.matches('/').count() != 1 || repo.starts_with('/') || repo.ends_with('/') {
            return Err(StateError::Config(format!(
                "repository must be 'owner/name', got '{repo}'"
            )));
        }
        if branch.is_empty() {
            return Err(StateError::Config("branch must not be empty".to_owned()));
        }
        if path.is_empty() || path.starts_with('/') {
            return Err(StateError::Config(format!(
                "path must be relative without a leading slash, got '{path}'"
            )));
        }
        if token.expose().is_empty() {
            return Err(StateError::Config("token must not be empty".to_owned()));
        }
        Ok(StateStore {
            repo,
            branch,
            path,
            token,
            http,
        })
    }

    fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<TransportResponse, StateError> {
        let mut headers: Vec<(&'static str, String)> = vec![
            ("Accept", "application/vnd.github+json".to_owned()),
            ("X-GitHub-Api-Version", API_VERSION.to_owned()),
            ("User-Agent", USER_AGENT.to_owned()),
            ("Authorization", format!("Bearer {}", self.token.expose())),
        ];
        let body_bytes = body.map(|value| {
            headers.push(("Content-Type", "application/json".to_owned()));
            value.to_string().into_bytes()
        });
        self.http
            .send(method, url, &headers, body_bytes.as_deref())
            .map_err(StateError::Transport)
    }

    fn contents_url(&self, reference: Option<&str>) -> String {
        let mut url = format!(
            "{API_BASE}/repos/{}/contents/{}",
            self.repo,
            percent_encode(&self.path)
        );
        if let Some(reference) = reference {
            url.push_str("?ref=");
            url.push_str(&percent_encode(reference));
        }
        url
    }

    fn ref_url(&self, branch: &str) -> String {
        format!(
            "{API_BASE}/repos/{}/git/ref/heads/{}",
            self.repo,
            percent_encode(branch)
        )
    }

    fn refs_url(&self) -> String {
        format!("{API_BASE}/repos/{}/git/refs", self.repo)
    }

    fn parse_body(&self, response: TransportResponse, context: &str) -> Result<Value, StateError> {
        serde_json::from_slice(&response.body).map_err(|e| StateError::Response {
            context: context.to_owned(),
            detail: e.to_string(),
        })
    }

    fn required_field<'a>(
        &self,
        body: &'a Value,
        pointer: &str,
        context: &str,
    ) -> Result<&'a str, StateError> {
        body.pointer(pointer)
            .and_then(Value::as_str)
            .ok_or_else(|| StateError::Response {
                context: context.to_owned(),
                detail: format!("missing string at '{pointer}'"),
            })
    }

    /// Read the current state document with its blob SHA.
    ///
    /// `Ok(None)` means the document (or the whole branch) does not exist
    /// yet. Use [`Self::ensure_branch`] to provision the branch, then
    /// [`Self::checkpoint`] without a head to create the document.
    pub fn read(&self) -> Result<Option<(Value, Head)>, StateError> {
        let response = self.request(Method::Get, &self.contents_url(Some(&self.branch)), None)?;
        match response.status {
            200 => {
                let body = self.parse_body(response, "contents")?;
                if body["encoding"].as_str() != Some("base64") {
                    return Err(StateError::Response {
                        context: "contents".to_owned(),
                        detail: format!("unsupported encoding {:?}", body["encoding"]),
                    });
                }
                let content = self.required_field(&body, "/content", "contents")?;
                // GitHub wraps base64 in newlines; strip all whitespace first.
                let cleaned: String = content.chars().filter(|c| !c.is_whitespace()).collect();
                let decoded =
                    STANDARD
                        .decode(cleaned.as_bytes())
                        .map_err(|e| StateError::Response {
                            context: "contents".to_owned(),
                            detail: format!("base64 decode failed: {e}"),
                        })?;
                let value: Value =
                    serde_json::from_slice(&decoded).map_err(|e| StateError::Response {
                        context: "state document".to_owned(),
                        detail: e.to_string(),
                    })?;
                let file_sha = self.required_field(&body, "/sha", "contents")?.to_owned();
                Ok(Some((value, Head { file_sha })))
            }
            404 => Ok(None),
            status => Err(StateError::Status {
                status,
                context: "read state document".to_owned(),
            }),
        }
    }

    /// Append one checkpoint commit that replaces the document with `value`.
    ///
    /// `head` must be the [`Head`] observed by the read this value derives
    /// from; `None` creates the document. A 409 means the document moved
    /// underneath — retry via [`Self::update`] instead of forcing this call.
    pub fn checkpoint(&self, value: &Value, head: Option<&Head>) -> Result<Commit, StateError> {
        let mut payload = json!({
            "message": CHECKPOINT_MESSAGE,
            "branch": self.branch,
            "content": STANDARD.encode(value.to_string().as_bytes()),
        });
        if let Some(head) = head {
            payload["sha"] = json!(head.file_sha);
        }
        let response = self.request(Method::Put, &self.contents_url(None), Some(payload))?;
        match response.status {
            200 | 201 => {
                let body = self.parse_body(response, "checkpoint")?;
                let commit_sha = self
                    .required_field(&body, "/commit/sha", "checkpoint")?
                    .to_owned();
                let file_sha = self
                    .required_field(&body, "/content/sha", "checkpoint")?
                    .to_owned();
                Ok(Commit {
                    commit_sha,
                    file_sha,
                })
            }
            404 => Err(StateError::BranchMissing {
                branch: self.branch.clone(),
            }),
            409 => Err(StateError::Status {
                status: 409,
                context: "checkpoint conflict".to_owned(),
            }),
            status => Err(StateError::Status {
                status,
                context: "checkpoint".to_owned(),
            }),
        }
    }

    /// Read-apply-checkpoint loop with optimistic concurrency: apply `f` to
    /// the current document (`None` when absent), checkpoint, and on a 409
    /// re-read and re-apply, up to [`DEFAULT_UPDATE_ATTEMPTS`] attempts.
    /// Exhausting the budget returns [`StateError::Conflict`] instead of
    /// clobbering concurrent checkpoints.
    pub fn update<F>(&self, mut f: F) -> Result<Commit, StateError>
    where
        F: FnMut(Option<&Value>) -> Value,
    {
        for attempt in 1..=DEFAULT_UPDATE_ATTEMPTS {
            let current = self.read()?;
            let next = f(current.as_ref().map(|(value, _)| value));
            let head = current.map(|(_, head)| head);
            match self.checkpoint(&next, head.as_ref()) {
                Ok(commit) => return Ok(commit),
                Err(StateError::Status { status: 409, .. })
                    if attempt < DEFAULT_UPDATE_ATTEMPTS =>
                {
                    continue;
                }
                Err(StateError::Status { status: 409, .. }) => {
                    return Err(StateError::Conflict {
                        attempts: DEFAULT_UPDATE_ATTEMPTS,
                    });
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the attempts loop returns on its last iteration")
    }

    /// Create the state branch from `base_branch` when it does not exist yet.
    ///
    /// Idempotent: an existing branch (409/422 from the refs API) is fine.
    /// After a deliberate state reset, provision the branch and checkpoint
    /// [`INITIAL_STATE`] as the first document.
    pub fn ensure_branch(&self, base_branch: &str) -> Result<(), StateError> {
        let response = self.request(Method::Get, &self.ref_url(base_branch), None)?;
        if response.status != 200 {
            return Err(StateError::Status {
                status: response.status,
                context: format!("read base branch ref '{base_branch}'"),
            });
        }
        let base_sha = self
            .required_field(
                &self.parse_body(response, "base branch ref")?,
                "/object/sha",
                "base branch ref",
            )?
            .to_owned();
        let response = self.request(
            Method::Post,
            &self.refs_url(),
            Some(json!({
                "ref": format!("refs/heads/{}", self.branch),
                "sha": base_sha,
            })),
        )?;
        match response.status {
            201 => Ok(()),
            409 | 422 => Ok(()), // the state branch already exists
            status => Err(StateError::Status {
                status,
                context: "create state branch".to_owned(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Commit, Method, StateError, StateStore, Token, percent_encode};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::{Value, json};
    use std::sync::Mutex;

    use super::{
        API_VERSION, CHECKPOINT_MESSAGE, DEFAULT_STATE_BRANCH, DEFAULT_STATE_PATH,
        DEFAULT_UPDATE_ATTEMPTS, Head, INITIAL_STATE,
    };

    #[derive(Clone)]
    struct Step {
        method: Method,
        url_prefix: String,
        status: u16,
        body: String,
    }

    fn step(method: Method, url_prefix: impl Into<String>, status: u16, body: String) -> Step {
        Step {
            method,
            url_prefix: url_prefix.into(),
            status,
            body,
        }
    }

    #[derive(Clone, Debug)]
    struct Call {
        method: Method,
        url: String,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    }

    #[derive(Default)]
    struct FakeTransport {
        steps: Mutex<Vec<Step>>,
        calls: Mutex<Vec<Call>>,
    }

    impl FakeTransport {
        fn with_steps(steps: Vec<Step>) -> Self {
            FakeTransport {
                steps: Mutex::new(steps),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl super::HttpTransport for FakeTransport {
        fn send(
            &self,
            method: Method,
            url: &str,
            headers: &[(&'static str, String)],
            body: Option<&[u8]>,
        ) -> Result<super::TransportResponse, String> {
            let mut steps = self.steps.lock().unwrap();
            assert!(!steps.is_empty(), "unexpected call: {method:?} {url}");
            let scripted = steps.remove(0);
            assert_eq!(method, scripted.method, "wrong method for {url}");
            assert!(
                url.starts_with(scripted.url_prefix.as_str()),
                "url {url} does not start with {}",
                scripted.url_prefix
            );
            self.calls.lock().unwrap().push(Call {
                method,
                url: url.to_owned(),
                headers: headers
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), value.clone()))
                    .collect(),
                body: body.map(<[u8]>::to_vec),
            });
            Ok(super::TransportResponse {
                status: scripted.status,
                body: scripted.body.into_bytes(),
            })
        }
    }

    fn store(http: FakeTransport) -> StateStore<FakeTransport> {
        StateStore::new(
            "owner/repo".to_owned(),
            DEFAULT_STATE_BRANCH.to_owned(),
            DEFAULT_STATE_PATH.to_owned(),
            Token::new("token-for-tests"),
            http,
        )
        .unwrap()
    }

    /// GitHub-style contents response with base64 wrapped in newlines, so the
    /// test exercises the whitespace stripping of the real parser.
    fn contents_get_body(value: &Value, file_sha: &str) -> String {
        let encoded = STANDARD.encode(value.to_string().as_bytes());
        let wrapped: Vec<String> = encoded
            .as_bytes()
            .chunks(8)
            .map(|chunk| String::from_utf8_lossy(chunk).to_string())
            .collect();
        json!({
            "content": wrapped.join("\n"),
            "encoding": "base64",
            "sha": file_sha,
        })
        .to_string()
    }

    fn contents_put_body(file_sha: &str, commit_sha: &str) -> String {
        json!({"content": {"sha": file_sha}, "commit": {"sha": commit_sha}}).to_string()
    }

    fn not_found() -> String {
        json!({"message": "Not Found"}).to_string()
    }

    fn request_body(call: &Call) -> Value {
        serde_json::from_slice(call.body.as_deref().expect("request must carry a body")).unwrap()
    }

    fn header<'a>(call: &'a Call, name: &str) -> &'a str {
        &call
            .headers
            .iter()
            .find(|(header_name, _)| header_name == name)
            .expect("header must be present")
            .1
    }

    const CONTENTS_PREFIX: &str = "https://api.github.com/repos/owner/repo/contents/";

    #[test]
    fn read_decodes_wrapped_base64_content() {
        let value = json!({"version": 1, "jobs": {"10": "2026-12-06"}});
        let store = store(FakeTransport::with_steps(vec![step(
            Method::Get,
            CONTENTS_PREFIX,
            200,
            contents_get_body(&value, "sha-a"),
        )]));
        let (decoded, head) = store.read().unwrap().expect("document must be present");
        assert_eq!(decoded, value);
        assert_eq!(
            head,
            Head {
                file_sha: "sha-a".to_owned(),
            }
        );
        let call = &store.http.calls.lock().unwrap()[0];
        assert_eq!(call.method, Method::Get);
        assert!(call.url.starts_with(&format!(
            "{CONTENTS_PREFIX}state.json?ref={DEFAULT_STATE_BRANCH}"
        )));
        assert_eq!(header(call, "Authorization"), "Bearer token-for-tests");
        assert_eq!(header(call, "X-GitHub-Api-Version"), API_VERSION);
        assert_eq!(header(call, "Accept"), "application/vnd.github+json");
        assert!(
            header(call, "User-Agent").starts_with("rust-serverless-bot-template-state-store/")
        );
        assert!(
            call.headers.iter().all(|(name, _)| *name != "Content-Type"),
            "GET must not carry a Content-Type header"
        );
    }

    #[test]
    fn read_missing_file_is_none() {
        let store = store(FakeTransport::with_steps(vec![step(
            Method::Get,
            CONTENTS_PREFIX,
            404,
            not_found(),
        )]));
        assert!(store.read().unwrap().is_none());
    }

    #[test]
    fn checkpoint_creation_omits_sha_and_sets_content_type() {
        let value = json!({"version": 1});
        let store = store(FakeTransport::with_steps(vec![step(
            Method::Put,
            CONTENTS_PREFIX,
            201,
            contents_put_body("sha-b", "commit-b"),
        )]));
        let commit = store.checkpoint(&value, None).unwrap();
        assert_eq!(
            commit,
            Commit {
                commit_sha: "commit-b".to_owned(),
                file_sha: "sha-b".to_owned(),
            }
        );
        let call = &store.http.calls.lock().unwrap()[0];
        assert_eq!(call.method, Method::Put);
        assert!(!call.url.contains('?'), "creation must not carry ?ref");
        assert_eq!(header(call, "Content-Type"), "application/json");
        let body = request_body(call);
        assert_eq!(body["message"], CHECKPOINT_MESSAGE);
        assert_eq!(body["branch"], DEFAULT_STATE_BRANCH);
        assert_eq!(
            body["content"].as_str().unwrap(),
            STANDARD.encode(value.to_string().as_bytes())
        );
        assert!(body.get("sha").is_none());
    }

    #[test]
    fn checkpoint_update_carries_file_sha() {
        let value = json!({"version": 2});
        let head = Head {
            file_sha: "sha-a".to_owned(),
        };
        let store = store(FakeTransport::with_steps(vec![step(
            Method::Put,
            CONTENTS_PREFIX,
            200,
            contents_put_body("sha-b", "commit-b"),
        )]));
        store.checkpoint(&value, Some(&head)).unwrap();
        let body = request_body(&store.http.calls.lock().unwrap()[0]);
        assert_eq!(body["sha"], "sha-a");
    }

    #[test]
    fn checkpoint_missing_branch_is_reported() {
        let store = store(FakeTransport::with_steps(vec![step(
            Method::Put,
            CONTENTS_PREFIX,
            404,
            not_found(),
        )]));
        let error = store.checkpoint(&json!({}), None).unwrap_err();
        assert!(
            matches!(error, StateError::BranchMissing { ref branch } if branch == DEFAULT_STATE_BRANCH),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn update_retries_conflict_with_reread_and_reapply() {
        let v1 = json!({"n": 1});
        let v2 = json!({"n": 2});
        let seen: Mutex<Vec<Option<Value>>> = Mutex::new(Vec::new());
        let store = store(FakeTransport::with_steps(vec![
            step(
                Method::Get,
                CONTENTS_PREFIX,
                200,
                contents_get_body(&v1, "sha-a"),
            ),
            step(
                Method::Put,
                CONTENTS_PREFIX,
                409,
                json!({"message": "conflict"}).to_string(),
            ),
            step(
                Method::Get,
                CONTENTS_PREFIX,
                200,
                contents_get_body(&v2, "sha-b"),
            ),
            step(
                Method::Put,
                CONTENTS_PREFIX,
                200,
                contents_put_body("sha-c", "commit-c"),
            ),
        ]));
        let commit = store
            .update(|current| {
                seen.lock().unwrap().push(current.cloned());
                let mut next = current.cloned().unwrap_or(json!({}));
                next["n"] = json!(next["n"].as_i64().unwrap_or(0) + 1);
                next
            })
            .unwrap();
        assert_eq!(
            commit,
            Commit {
                commit_sha: "commit-c".to_owned(),
                file_sha: "sha-c".to_owned(),
            }
        );
        assert_eq!(*seen.lock().unwrap(), vec![Some(v1), Some(v2.clone())]);
        let calls = store.http.calls.lock().unwrap();
        assert_eq!(calls.len(), 4, "one conflict round plus the successful one");
        assert_eq!(request_body(&calls[1])["sha"], "sha-a");
        assert_eq!(request_body(&calls[3])["sha"], "sha-b");
        let expected_next = {
            let mut next = v2.clone();
            next["n"] = json!(3);
            next
        };
        assert_eq!(
            request_body(&calls[3])["content"].as_str().unwrap(),
            STANDARD.encode(expected_next.to_string().as_bytes())
        );
    }

    #[test]
    fn update_exhausts_conflict_budget() {
        let value = json!({"n": 1});
        let mut steps = Vec::new();
        for _ in 0..DEFAULT_UPDATE_ATTEMPTS {
            steps.push(step(
                Method::Get,
                CONTENTS_PREFIX,
                200,
                contents_get_body(&value, "sha-a"),
            ));
            steps.push(step(
                Method::Put,
                CONTENTS_PREFIX,
                409,
                json!({"message": "conflict"}).to_string(),
            ));
        }
        let store = store(FakeTransport::with_steps(steps));
        let error = store
            .update(|current| {
                let mut next = current.cloned().unwrap_or(json!({}));
                next["n"] = json!(2);
                next
            })
            .unwrap_err();
        assert!(
            matches!(error, StateError::Conflict { attempts } if attempts == DEFAULT_UPDATE_ATTEMPTS),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            store.http.calls.lock().unwrap().len(),
            DEFAULT_UPDATE_ATTEMPTS * 2
        );
    }

    #[test]
    fn update_creates_document_when_absent() {
        let seen: Mutex<Vec<Option<Value>>> = Mutex::new(Vec::new());
        let store = store(FakeTransport::with_steps(vec![
            step(Method::Get, CONTENTS_PREFIX, 404, not_found()),
            step(
                Method::Put,
                CONTENTS_PREFIX,
                201,
                contents_put_body("sha-b", "commit-b"),
            ),
        ]));
        store
            .update(|current| {
                seen.lock().unwrap().push(current.cloned());
                let mut next = current.cloned().unwrap_or(json!({}));
                next["version"] = json!(1);
                next
            })
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![None]);
        let body = request_body(&store.http.calls.lock().unwrap()[1]);
        assert!(body.get("sha").is_none(), "creation must not send a sha");
        assert_eq!(
            body["content"].as_str().unwrap(),
            STANDARD.encode(json!({"version": 1}).to_string().as_bytes())
        );
    }

    #[test]
    fn ensure_branch_creates_from_base() {
        let refs_prefix = "https://api.github.com/repos/owner/repo/git/";
        let store = store(FakeTransport::with_steps(vec![
            step(
                Method::Get,
                format!("{refs_prefix}ref/heads/"),
                200,
                json!({"object": {"sha": "base-1"}}).to_string(),
            ),
            step(
                Method::Post,
                format!("{refs_prefix}refs"),
                201,
                "{}".to_owned(),
            ),
        ]));
        store.ensure_branch("main").unwrap();
        let calls = store.http.calls.lock().unwrap();
        assert_eq!(calls[0].url, format!("{refs_prefix}ref/heads/main"));
        assert_eq!(calls[1].url, format!("{refs_prefix}refs"));
        let body = request_body(&calls[1]);
        assert_eq!(body["ref"], format!("refs/heads/{DEFAULT_STATE_BRANCH}"));
        assert_eq!(body["sha"], "base-1");
    }

    #[test]
    fn ensure_branch_accepts_existing() {
        for conflict_status in [409u16, 422] {
            let refs_prefix = "https://api.github.com/repos/owner/repo/git/";
            let store = store(FakeTransport::with_steps(vec![
                step(
                    Method::Get,
                    format!("{refs_prefix}ref/heads/"),
                    200,
                    json!({"object": {"sha": "base-1"}}).to_string(),
                ),
                step(
                    Method::Post,
                    format!("{refs_prefix}refs"),
                    conflict_status,
                    "{}".to_owned(),
                ),
            ]));
            store.ensure_branch("main").unwrap();
        }
    }

    #[test]
    fn ensure_branch_missing_base_fails() {
        let refs_prefix = "https://api.github.com/repos/owner/repo/git/";
        let store = store(FakeTransport::with_steps(vec![step(
            Method::Get,
            format!("{refs_prefix}ref/heads/"),
            404,
            not_found(),
        )]));
        let error = store.ensure_branch("main").unwrap_err();
        assert!(
            matches!(error, StateError::Status { status: 404, .. }),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn token_debug_is_redacted() {
        let token = Token::new("supersecret-token");
        assert!(!format!("{token:?}").contains("supersecret"));
        let store = StateStore::new(
            "owner/repo".to_owned(),
            DEFAULT_STATE_BRANCH.to_owned(),
            DEFAULT_STATE_PATH.to_owned(),
            Token::new("supersecret-token"),
            FakeTransport::default(),
        )
        .unwrap();
        assert!(!format!("{store:?}").contains("supersecret"));
    }

    #[test]
    fn percent_encode_covers_unreserved_and_specials() {
        assert_eq!(percent_encode("delivery-state"), "delivery-state");
        assert_eq!(percent_encode("v1.2-3_4~5"), "v1.2-3_4~5");
        assert_eq!(percent_encode("feature/x"), "feature%2Fx");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert!(percent_encode("х").contains("%D1%85"));
    }

    #[test]
    fn branch_with_slash_is_encoded_in_url() {
        let store = StateStore::new(
            "owner/repo".to_owned(),
            "feature/x".to_owned(),
            DEFAULT_STATE_PATH.to_owned(),
            Token::new("token-for-tests"),
            FakeTransport::with_steps(vec![step(Method::Get, CONTENTS_PREFIX, 404, not_found())]),
        )
        .unwrap();
        assert!(store.read().unwrap().is_none());
        assert!(
            store.http.calls.lock().unwrap()[0]
                .url
                .ends_with("?ref=feature%2Fx")
        );
    }

    #[test]
    fn new_rejects_malformed_configuration() {
        for (repo, branch, path, token) in [
            ("repo-without-owner", "b", "p.json", "t"),
            ("owner/repo", "", "p.json", "t"),
            ("owner/repo", "b", "/abs.json", "t"),
            ("owner/repo", "b", "p.json", ""),
        ] {
            let error = StateStore::new(
                repo.to_owned(),
                branch.to_owned(),
                path.to_owned(),
                Token::new(token),
                FakeTransport::default(),
            )
            .unwrap_err();
            assert!(
                matches!(error, StateError::Config(_)),
                "unexpected: {error:?}"
            );
        }
    }

    #[test]
    fn initial_state_constant_is_valid_json() {
        let parsed: Value = serde_json::from_str(INITIAL_STATE).unwrap();
        assert_eq!(parsed["version"], 1);
    }
}
