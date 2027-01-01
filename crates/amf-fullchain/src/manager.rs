//! Full-chain process manager matching Python `agent_runtime/product/full_chain_manager.py`,
//! hardened to spawn new process groups and terminate the whole group so child servers never leak.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedService {
    pub name: String,
    pub cmd: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub env: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub name: String,
    pub pid: u32,
    pub started_at_s: f64,
    pub cmd: Vec<String>,
    pub log_path: Option<PathBuf>,
}

impl ProcessInfo {
    pub fn to_python_status(&self) -> Value {
        serde_json::json!({
            "pid": self.pid,
            "started_at_s": self.started_at_s,
            "log_path": self.log_path.as_ref().map(|p| p.display().to_string()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct FullChainConfig {
    pub repo_root: PathBuf,
    pub logs_dir: PathBuf,
    pub pid_dir: PathBuf,
    pub enabled: bool,
    pub allowed_tenants: Option<Vec<String>>,
    pub allowed_workspaces: Option<Vec<String>>,
    pub allowed_actions: Option<Vec<String>>,
}

impl FullChainConfig {
    pub fn from_env(repo_root: Option<PathBuf>) -> Self {
        let root = repo_root
            .clone()
            .unwrap_or_else(Self::default_repo_root);
        let parse_list = |name: &str| {
            std::env::var(name).ok().and_then(|s| {
                let v: Vec<String> = s
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect();
                if v.is_empty() {
                    None
                } else {
                    Some(v)
                }
            })
        };
        let enabled = std::env::var("FULL_CHAIN_CONTROL_ENABLED")
            .map(|v| v == "1")
            .unwrap_or(false);
        Self {
            logs_dir: root.join("logs/full_chain"),
            pid_dir: root.join(".runtime/full_chain"),
            repo_root: root,
            enabled,
            allowed_tenants: parse_list("FULL_CHAIN_CONTROL_ALLOWED_TENANTS"),
            allowed_workspaces: parse_list("FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES"),
            allowed_actions: parse_list("FULL_CHAIN_CONTROL_ALLOWED_ACTIONS"),
        }
    }

    /// Root directory for `logs/full_chain` (Python `_REPO_ROOT`, independent of process cwd).
    pub fn log_root_from(explicit: Option<PathBuf>) -> PathBuf {
        if let Some(explicit) = explicit {
            return explicit;
        }
        for key in ["FULL_CHAIN_REPO_ROOT", "AMF_REPO_ROOT"] {
            if let Ok(v) = std::env::var(key) {
                if !v.trim().is_empty() {
                    return PathBuf::from(v.trim());
                }
            }
        }
        if let Some(m) = compile_manifest_repo_root() {
            if m.join("crates").is_dir() {
                return m;
            }
        }
        std::env::current_dir().unwrap_or_default()
    }

    /// Python `_full_chain_manager_for_ctx`: `t_<tenant>__ws_<workspace>` slug.
    pub fn scoped(&self, tenant_id: &str, workspace_id: &str) -> Self {
        let scope = scope_slug(tenant_id, workspace_id);
        let mut out = self.clone();
        out.logs_dir = self.repo_root.join("logs/full_chain").join(&scope);
        out.pid_dir = self
            .repo_root
            .join(".runtime/full_chain")
            .join(&scope);
        out
    }

    /// Python `_REPO_ROOT` for full-chain logs (`portal_helpers.py` parents[3]) is independent
    /// of process cwd. Priority: `FULL_CHAIN_REPO_ROOT` / `AMF_REPO_ROOT` env -> source checkout
    /// root (`CARGO_MANIFEST_DIR/../..` when `crates/` exists) -> current working directory.
    pub fn default_repo_root() -> PathBuf {
        for key in ["FULL_CHAIN_REPO_ROOT", "AMF_REPO_ROOT"] {
            if let Ok(v) = std::env::var(key) {
                if !v.trim().is_empty() {
                    return PathBuf::from(v.trim());
                }
            }
        }
        if let Some(m) = compile_manifest_repo_root() {
            if m.join("crates").is_dir() {
                return m;
            }
        }
        std::env::current_dir().unwrap_or_default()
    }
}

fn compile_manifest_repo_root() -> Option<PathBuf> {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
}

fn slug_fragment(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .take(128)
        .collect();
    if cleaned.is_empty() {
        "unknown".into()
    } else {
        cleaned
    }
}

/// Python `portal_helpers._full_chain_manager_for_ctx`:
/// `scope = f"t_{_slug(tenant_id)}__ws_{_slug(workspace_id)}"`.
pub fn scope_slug(tenant_id: &str, workspace_id: &str) -> String {
    format!(
        "t_{}__ws_{}",
        slug_fragment(tenant_id),
        slug_fragment(workspace_id)
    )
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum FullChainError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Unauthorized(String),
}

impl FullChainError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::InvalidInput(_) => 400,
            Self::Unauthorized(_) => 401,
            Self::NotFound(_) => 404,
            Self::Forbidden(_) => 403,
            Self::Unavailable(_) => 503,
        }
    }
}

struct RunningEntry {
    info: ProcessInfo,
    child: tokio::process::Child,
}

pub struct FullChainManager {
    pub config: FullChainConfig,
    inner: Mutex<HashMap<String, RunningEntry>>,
    lifecycle: Arc<Mutex<()>>,
    known_services: Vec<String>,
}

impl FullChainManager {
    pub fn new(config: FullChainConfig) -> Arc<Self> {
        // Python FullChainManager.__init__ creates logs_dir and pid_dir (mkdir parents=True, exist_ok=True).
        let _ = std::fs::create_dir_all(&config.logs_dir);
        let _ = std::fs::create_dir_all(&config.pid_dir);
        Arc::new(Self {
            config,
            inner: Mutex::new(HashMap::new()),
            lifecycle: Arc::new(Mutex::new(())),
            known_services: vec![
                "memory_service".into(),
                "gateway".into(),
                "distill_worker".into(),
            ],
        })
    }

    /// Return a manager view scoped to `t_<tenant>__ws_<workspace>` (Python per-tenant/ws isolation).
    pub fn for_scope(&self, tenant_id: &str, workspace_id: &str) -> Arc<Self> {
        Self::new(self.config.scoped(tenant_id, workspace_id))
    }

    pub fn known_services(&self) -> Vec<String> {
        self.known_services.clone()
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.config.logs_dir.clone()
    }

    pub fn repo_root(&self) -> PathBuf {
        self.config.repo_root.clone()
    }

    fn pid_file(&self, service_name: &str) -> PathBuf {
        self.config.pid_dir.join(format!("{service_name}.pid"))
    }

    fn read_pid_file(&self, service_name: &str) -> Option<u32> {
        let pid = std::fs::read_to_string(self.pid_file(service_name))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        match pid {
            Some(p) if is_safe_target_pid(p) => Some(p),
            Some(_) => {
                // Reject and clean up dangerous or stale pid files (1, > i32::MAX, self, 0).
                self.unlink_pid_file(service_name);
                None
            }
            None => None,
        }
    }

    fn write_pid_file(&self, service_name: &str, pid: u32) {
        let path = self.pid_file(service_name);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, format!("{pid}\n"));
    }

    fn unlink_pid_file(&self, service_name: &str) {
        let _ = std::fs::remove_file(self.pid_file(service_name));
    }

    pub fn logs_path(&self, service_name: &str) -> Option<PathBuf> {
        if !self.is_known_log_service(service_name) {
            return None;
        }
        if let Ok(g) = self.inner.try_lock() {
            if let Some(entry) = g.get(service_name) {
                if let Some(path) = &entry.info.log_path {
                    if let Some(safe) = confined_log_file(&self.config.logs_dir, path) {
                        return Some(safe);
                    }
                }
            }
        }
        for dir in self.log_dir_candidates() {
            let candidate = dir.join(format!("{service_name}.log"));
            if let Some(safe) = confined_log_file(&dir, &candidate) {
                return Some(safe);
            }
        }
        None
    }

    /// Allow `known_services()` and service names this manager actually tracks (spawned services),
    /// never arbitrary caller-supplied names that merely happen to end with `.log` on disk.
    fn is_known_log_service(&self, service_name: &str) -> bool {
        if !is_safe_service_name(service_name) {
            return false;
        }
        if self.known_services.iter().any(|k| k == service_name) {
            return true;
        }
        if let Ok(g) = self.inner.try_lock() {
            return g.contains_key(service_name);
        }
        false
    }

    /// Search order for scoped logs (`t_<tenant>__ws_<workspace>`):
    /// 1. This manager's configured `logs_dir` (live spawned logs for this scope).
    /// 2. Python `_REPO_ROOT` (`FULL_CHAIN_REPO_ROOT` / `AMF_REPO_ROOT` override, then source root).
    /// 3. Process cwd (matches servers launched from a repository checkout root).
    fn log_dir_candidates(&self) -> Vec<PathBuf> {
        let mut out = vec![self.config.logs_dir.clone()];
        if let Some(scope) = self.scope_fragment() {
            // Fallback to process cwd's scoped logs directory (e.g. local runs from checkout root).
            if let Ok(cwd) = std::env::current_dir() {
                let d = cwd.join("logs/full_chain").join(&scope);
                if !out.contains(&d) {
                    out.push(d);
                }
            }
        }
        out
    }

    fn scope_fragment(&self) -> Option<String> {
        self.config
            .logs_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| s.starts_with("t_"))
    }

    pub async fn status(&self) -> HashMap<String, ProcessInfo> {
        let mut out = HashMap::new();
        let mut g = self.inner.lock().await;
        g.retain(|name, entry| {
            let alive = is_running(entry);
            if !alive {
                self.unlink_pid_file(name);
            }
            alive
        });
        for (name, entry) in g.iter() {
            if self.known_services.iter().any(|k| k == name) {
                out.insert(name.clone(), entry.info.clone());
            }
        }
        drop(g);

        for name in &self.known_services {
            if let Some(pid) = self.read_pid_file(name) {
                if !pid_exists(pid) {
                    self.unlink_pid_file(name);
                    continue;
                }
                if out.contains_key(name) {
                    continue;
                }
                out.insert(
                    name.clone(),
                    ProcessInfo {
                        name: name.clone(),
                        pid,
                        started_at_s: 0.0,
                        cmd: Vec::new(),
                        log_path: Some(self.config.logs_dir.join(format!("{name}.log"))),
                    },
                );
            }
        }
        out
    }

    pub async fn start(
        &self,
        service: ManagedService,
        quiet: bool,
    ) -> Result<ProcessInfo, FullChainError> {
        self.start_locked(service, quiet, None).await
    }

    async fn start_locked(
        &self,
        service: ManagedService,
        quiet: bool,
        lifecycle_guard: Option<OwnedMutexGuard<()>>,
    ) -> Result<ProcessInfo, FullChainError> {
        let _guard = match lifecycle_guard {
            Some(g) => g,
            None => self.lifecycle.clone().lock_owned().await,
        };
        let mut g = self.inner.lock().await;
        if let Some(entry) = g.get_mut(&service.name) {
            if is_running(entry) {
                return Ok(entry.info.clone());
            }
            g.remove(&service.name);
            self.unlink_pid_file(&service.name);
        }
        if let Some(pid) = self.read_pid_file(&service.name).filter(|p| pid_exists(*p)) {
            return Ok(ProcessInfo {
                name: service.name.clone(),
                pid,
                started_at_s: 0.0,
                cmd: service.cmd.clone(),
                log_path: if quiet {
                    Some(self.config.logs_dir.join(format!("{}.log", service.name)))
                } else {
                    None
                },
            });
        }
        let Some((program, args)) = service.cmd.split_first() else {
            return Err(FullChainError::InvalidInput(format!(
                "empty command for {}",
                service.name
            )));
        };
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args).current_dir(&service.cwd);
        // Inherit parent env like Python `dict(os.environ); env.update(service.env)`.
        for (k, v) in &service.env {
            match v {
                Value::String(s) => cmd.env(k, s),
                Value::Null => cmd.env_remove(k),
                other => cmd.env(k, other.to_string()),
            };
        }
        // Own process group so `stop` kills grandchildren as well and never touches our group.
        #[cfg(unix)]
        cmd.process_group(0);
        cmd.kill_on_drop(false);

        let log_path = if quiet {
            let path = self.config.logs_dir.join(format!("{}.log", service.name));
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    FullChainError::Unavailable(format!("create log dir failed: {e}"))
                })?;
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| FullChainError::Unavailable(format!("open log file: {e}")))?;
            let stderr_file = file
                .try_clone()
                .map_err(|e| FullChainError::Unavailable(format!("clone log file: {e}")))?;
            cmd.stdout(std::process::Stdio::from(file))
                .stderr(std::process::Stdio::from(stderr_file));
            Some(path)
        } else {
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            None
        };

        let mut child = cmd.spawn().map_err(|e| {
            FullChainError::Unavailable(format!("spawn {} failed: {e}", service.name))
        })?;
        let pid = child.id().unwrap_or(0);
        // Guard against spawning a process that exits immediately with an exec failure.
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return Err(FullChainError::Unavailable(format!(
                    "spawn {} exited immediately with {status}",
                    service.name
                )));
            }
        }

        let started_at_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let info = ProcessInfo {
            name: service.name.clone(),
            pid,
            started_at_s,
            cmd: service.cmd.clone(),
            log_path,
        };
        self.write_pid_file(&service.name, pid);
        g.insert(
            service.name.clone(),
            RunningEntry {
                info: info.clone(),
                child,
            },
        );
        Ok(info)
    }

    pub async fn start_group(
        &self,
        services: &[ManagedService],
        quiet: bool,
        health_urls: &HashMap<String, String>,
        health_timeout_s: f64,
        rollback_on_failure: bool,
    ) -> Result<HashMap<String, ProcessInfo>, FullChainError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(500))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let mut out = HashMap::new();
        let mut started_names = Vec::new();
        for svc in services {
            let started = self.start(svc.clone(), quiet).await;
            let info = match started {
                Ok(info) => info,
                Err(e) => {
                    if rollback_on_failure {
                        self.rollback(&started_names).await;
                    }
                    return Err(e);
                }
            };
            out.insert(svc.name.clone(), info);
            started_names.push(svc.name.clone());
            if let Some(url) = health_urls.get(&svc.name) {
                if !is_safe_health_check_url(url) {
                    if rollback_on_failure {
                        self.rollback(&started_names).await;
                    }
                    return Err(FullChainError::InvalidInput(format!(
                        "unsafe health check URL for {}: scheme/userinfo not allowed",
                        svc.name
                    )));
                }
                if !wait_http_ok(&client, url, health_timeout_s).await {
                    if rollback_on_failure {
                        self.rollback(&started_names).await;
                    }
                    return Err(FullChainError::Unavailable(format!(
                        "health check failed for {}",
                        svc.name
                    )));
                }
            }
        }
        Ok(out)
    }

    async fn rollback(&self, started_names: &[String]) {
        for name in started_names.iter().rev() {
            let _ = self.stop(name, 2.0).await;
        }
    }

    pub async fn stop(&self, service_name: &str, timeout_s: f64) -> bool {
        let mut g = self.inner.lock().await;
        let timeout = Duration::from_secs_f64(timeout_s.max(0.05));
        if let Some(mut entry) = g.remove(service_name) {
            let pid = entry.info.pid;
            if !is_safe_target_pid(pid) {
                let _ = entry.child.start_kill();
                self.unlink_pid_file(service_name);
                return false;
            }
            if !is_running(&mut entry) {
                let _ = entry.child.start_kill();
                self.unlink_pid_file(service_name);
                return false;
            }
            // Spawned with process_group(0): this pid is its own process group leader.
            signal_group_or_pid_inner(pid, false, true);
            let deadline = tokio::time::Instant::now() + timeout;
            while tokio::time::Instant::now() < deadline {
                let exited = entry.child.try_wait().ok().flatten().is_some();
                if exited {
                    signal_group_force_kill_inner(pid, true);
                    self.unlink_pid_file(service_name);
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let _ = entry.child.start_kill();
            signal_pid_raw(pid as i32, SIGKILL);
            signal_group_force_kill_inner(pid, true);
            let _ = tokio::time::timeout(Duration::from_secs(1), entry.child.wait()).await;
            self.unlink_pid_file(service_name);
            return true;
        }
        drop(g);

        let Some(pid) = self.read_pid_file(service_name) else {
            self.unlink_pid_file(service_name);
            return false;
        };
        if !pid_exists(pid) {
            self.unlink_pid_file(service_name);
            return false;
        }
        signal_group_or_pid(pid, false);
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if !pid_exists(pid) {
                signal_group_force_kill(pid);
                self.unlink_pid_file(service_name);
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        signal_pid_raw(pid as i32, SIGKILL);
        signal_group_force_kill(pid);
        self.unlink_pid_file(service_name);
        true
    }

    pub async fn stop_all(&self) {
        let mut names: Vec<String> = self.status().await.into_keys().collect();
        let g = self.inner.lock().await;
        for k in g.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
        drop(g);
        for name in names {
            let _ = self.stop(&name, 2.0).await;
        }
    }

    pub async fn restart_group(
        &self,
        services: &[ManagedService],
        quiet: bool,
        health_urls: &HashMap<String, String>,
        health_timeout_s: f64,
    ) -> Result<HashMap<String, ProcessInfo>, FullChainError> {
        // Only stop services that are part of this group or known to the manager (Python restart
        // semantics on scoped manager replace the full chain).
        let mut to_stop: Vec<String> = services.iter().map(|s| s.name.clone()).collect();
        let known = self.status().await;
        for name in known.keys() {
            if !to_stop.contains(name) {
                to_stop.push(name.clone());
            }
        }
        let mut set = HashSet::new();
        for name in to_stop {
            if set.insert(name.clone()) {
                let _ = self.stop(&name, 2.0).await;
            }
        }
        self.start_group(services, quiet, health_urls, health_timeout_s, true)
            .await
    }
}

fn is_running(entry: &mut RunningEntry) -> bool {
    entry.child.try_wait().ok().flatten().is_none()
}

fn is_safe_service_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn confined_log_file(base_dir: &std::path::Path, candidate: &std::path::Path) -> Option<PathBuf> {
    if !candidate.is_file() {
        return None;
    }
    let canon_dir = base_dir.canonicalize().ok()?;
    let canon_file = candidate.canonicalize().ok()?;
    if canon_file.parent()? != canon_dir {
        return None;
    }
    Some(canon_file)
}

pub(crate) fn is_safe_health_check_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Ok(u) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    u.host_str().map(|h| !h.is_empty()).unwrap_or(false)
}

async fn wait_http_ok(client: &reqwest::Client, url: &str, timeout_s: f64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(url).send().await {
            let code = resp.status().as_u16();
            // Redirects are not followed (credential/SSRF hardening): treat 3xx and 5xx as not-ready;
            // keep Python's acceptance of 4xx client-error responses (e.g. 401 on a live endpoint).
            if (200..300).contains(&code) || (400..500).contains(&code) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

fn pid_exists(pid: u32) -> bool {
    if !is_safe_target_pid(pid) {
        return false;
    }
    #[cfg(unix)]
    unsafe {
        if c_kill(pid as i32, 0) == 0 {
            return true;
        }
        // EPERM means the process exists but is owned by someone else (Python parity).
        std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[cfg(unix)]
fn signal_pid_raw(pid: i32, sig: i32) {
    // Defense in depth: never emit kill(0), kill(-1), kill(1), or signals to our own pid/pgid.
    let self_pid = std::process::id() as i32;
    if pid == 0
        || pid == -1
        || pid == 1
        || pid == self_pid
        || pid == -self_pid
        || pid == -own_pgid()
    {
        return;
    }
    unsafe {
        c_kill(pid, sig);
    }
}

#[cfg(not(unix))]
fn signal_pid_raw(_pid: i32, _sig: i32) {}

#[cfg(unix)]
fn is_safe_target_pid(pid: u32) -> bool {
    pid > 1 && pid <= i32::MAX as u32 && pid != std::process::id()
}

#[cfg(unix)]
fn own_pgid() -> i32 {
    unsafe { c_getpgrp() }
}

#[cfg(not(unix))]
fn own_pgid() -> i32 {
    -1
}

#[cfg(unix)]
fn process_group_of(pid: u32) -> Option<i32> {
    if !is_safe_target_pid(pid) {
        return None;
    }
    let pgid = unsafe { c_getpgid(pid as i32) };
    if pgid > 1 {
        Some(pgid)
    } else {
        None
    }
}

#[cfg(not(unix))]
fn process_group_of(_pid: u32) -> Option<i32> {
    None
}

fn signal_group_or_pid(pid: u32, force: bool) {
    signal_group_or_pid_inner(pid, force, false);
}

fn signal_group_or_pid_inner(pid: u32, force: bool, known_group: bool) {
    let sig = if force { SIGKILL } else { SIGTERM };
    if !is_safe_target_pid(pid) {
        return;
    }
    let pgid = process_group_of(pid);
    let is_leader = pgid == Some(pid as i32) && (pid as i32) != own_pgid();
    if is_leader || (known_group && (pid as i32) != own_pgid()) {
        // Negative target is -(pid as i32) with pid in 2..=i32::MAX, so it is in -2..=-i32::MAX
        // and never -1. Only signal groups matching this pid, never another group.
        signal_pid_raw(-(pid as i32), sig);
    }
    // Positive pid signal covers non-leader targets and mismatched pgids safely.
    signal_pid_raw(pid as i32, sig);
}

#[cfg(not(unix))]
fn signal_group_or_pid(_pid: u32, _force: bool) {}

#[cfg(unix)]
fn signal_group_force_kill(pid: u32) {
    signal_group_force_kill_inner(pid, false);
}

#[cfg(unix)]
fn signal_group_force_kill_inner(pid: u32, known_group: bool) {
    if !is_safe_target_pid(pid) || (pid as i32) == own_pgid() {
        return;
    }
    // Reap any lingering grandchildren in the same process group.
    // Only when pgid == pid is verified on a live leader, or for our own spawned group.
    if process_group_of(pid) == Some(pid as i32) || known_group {
        signal_pid_raw(-(pid as i32), SIGKILL);
    }
}

#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const EPERM: i32 = 1;

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn c_kill(pid: i32, sig: i32) -> i32;
    #[link_name = "getpgid"]
    fn c_getpgid(pid: i32) -> i32;
    #[link_name = "getpgrp"]
    fn c_getpgrp() -> i32;
}

#[cfg(not(unix))]
fn signal_group_force_kill(_pid: u32) {}
