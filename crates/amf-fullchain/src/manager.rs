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
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let state_root = repo_root.clone().unwrap_or_else(|| cwd.clone());
        let log_root = Self::log_root_from(repo_root);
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
            logs_dir: log_root.join("logs/full_chain"),
            pid_dir: state_root.join(".runtime/full_chain"),
            repo_root: state_root,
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
        let scope = format!(
            "t_{}__ws_{}",
            slug_fragment(tenant_id),
            slug_fragment(workspace_id)
        );
        let mut out = self.clone();
        let log_root = Self::log_root_from(None);
        out.logs_dir = log_root.join("logs").join("full_chain").join(&scope);
        // Pid files track processes spawned by THIS running server: keep them under its own cwd
        // so temp-cwd servers never create `.runtime` inside the source checkout root.
        let pid_root = std::env::current_dir().unwrap_or_else(|_| self.repo_root.clone());
        out.pid_dir = pid_root.join(".runtime/full_chain").join(&scope);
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
        // Lazily create directories only when spawning (never on read-only status/logs calls).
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
        std::fs::read_to_string(self.pid_file(service_name))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|p| *p > 0)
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
        if !is_safe_service_name(service_name) {
            return None;
        }
        if let Ok(g) = self.inner.try_lock() {
            if let Some(entry) = g.get(service_name) {
                if let Some(path) = &entry.info.log_path {
                    return Some(path.clone());
                }
            }
        }
        for dir in self.log_dir_candidates() {
            let candidate = dir.join(format!("{service_name}.log"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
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
            if !is_running(&mut entry) {
                let _ = entry.child.start_kill();
                self.unlink_pid_file(service_name);
                return false;
            }
            let pid = entry.info.pid;
            signal_group_or_pid(pid, false);
            let deadline = tokio::time::Instant::now() + timeout;
            while tokio::time::Instant::now() < deadline {
                let exited = entry.child.try_wait().ok().flatten().is_some();
                if exited {
                    signal_group_force_kill(pid);
                    self.unlink_pid_file(service_name);
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let _ = entry.child.start_kill();
            signal_pid_raw(pid as i32, SIGKILL);
            signal_group_force_kill(pid);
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
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

async fn wait_http_ok(client: &reqwest::Client, url: &str, timeout_s: f64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(url).send().await {
            let code = resp.status().as_u16();
            // Python `_wait_http_ok` accepts 200 <= status < 500.
            if (200..500).contains(&code) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

fn pid_exists(pid: u32) -> bool {
    if pid == 0 {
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
    unsafe {
        c_kill(pid, sig);
    }
}

#[cfg(not(unix))]
fn signal_pid_raw(_pid: i32, _sig: i32) {}

#[cfg(unix)]
fn signal_group_or_pid(pid: u32, force: bool) {
    let sig = if force { SIGKILL } else { SIGTERM };
    // Child spawned with process_group(0) has pgid == pid.
    signal_pid_raw(-(pid as i32), sig);
    signal_pid_raw(pid as i32, sig);
}

#[cfg(not(unix))]
fn signal_group_or_pid(_pid: u32, _force: bool) {}

#[cfg(unix)]
fn signal_group_force_kill(pid: u32) {
    // Reap any lingering grandchildren in the same process group.
    signal_pid_raw(-(pid as i32), SIGKILL);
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
}

#[cfg(not(unix))]
fn signal_group_force_kill(_pid: u32) {}
