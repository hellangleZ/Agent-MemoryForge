use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;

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
        let root = repo_root.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let parse_list = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty())
        };
        Self {
            logs_dir: root.join("logs/full_chain"),
            pid_dir: root.join(".runtime/full_chain"),
            repo_root: root,
            enabled: std::env::var("FULL_CHAIN_CONTROL_ENABLED").ok().as_deref() == Some("1"),
            allowed_tenants: parse_list("FULL_CHAIN_CONTROL_ALLOWED_TENANTS"),
            allowed_workspaces: parse_list("FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES"),
            allowed_actions: parse_list("FULL_CHAIN_CONTROL_ALLOWED_ACTIONS"),
        }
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
}

impl FullChainError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::InvalidInput(_) => 400,
            Self::NotFound(_) => 404,
            Self::Forbidden(_) => 403,
            Self::Unavailable(_) => 503,
        }
    }
}

struct RunningEntry {
    info: ProcessInfo,
    child: Option<tokio::process::Child>,
}

pub struct FullChainManager {
    pub config: FullChainConfig,
    inner: Mutex<HashMap<String, RunningEntry>>,
    known_services: Vec<String>,
}

impl FullChainManager {
    pub fn new(config: FullChainConfig) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&config.logs_dir);
        let _ = std::fs::create_dir_all(&config.pid_dir);
        Arc::new(Self {
            config,
            inner: Mutex::new(HashMap::new()),
            known_services: vec![
                "memory_service".into(),
                "gateway".into(),
                "distill_worker".into(),
            ],
        })
    }

    pub fn known_services(&self) -> Vec<String> {
        self.known_services.clone()
    }

    fn pid_file(&self, service_name: &str) -> PathBuf {
        self.config.pid_dir.join(format!("{service_name}.pid"))
    }

    fn read_pid_file(&self, service_name: &str) -> Option<u32> {
        std::fs::read_to_string(self.pid_file(service_name))
            .ok()
            .and_then(|s| s.trim().parse().ok())
    }

    fn write_pid_file(&self, service_name: &str, pid: u32) {
        let _ = std::fs::write(self.pid_file(service_name), format!("{pid}\n"));
    }

    fn unlink_pid_file(&self, service_name: &str) {
        let _ = std::fs::remove_file(self.pid_file(service_name));
    }

    pub fn logs_path(&self, service_name: &str) -> Option<PathBuf> {
        if !self.known_services.iter().any(|s| s == service_name) {
            return None;
        }
        let candidate = self.config.logs_dir.join(format!("{service_name}.log"));
        if candidate.exists() {
            Some(candidate)
        } else {
            None
        }
    }

    pub async fn status(&self) -> HashMap<String, ProcessInfo> {
        let mut out = HashMap::new();
        let mut g = self.inner.lock().await;
        for name in &self.known_services {
            if let Some(entry) = g.get_mut(name) {
                let alive = entry
                    .child
                    .as_mut()
                    .and_then(|c| c.try_wait().ok().flatten())
                    .is_none();
                if alive {
                    out.insert(name.clone(), entry.info.clone());
                } else {
                    self.unlink_pid_file(name);
                }
            } else if let Some(pid) = self.read_pid_file(name) {
                if pid_exists(pid) {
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
                } else {
                    self.unlink_pid_file(name);
                }
            }
        }
        out
    }

    pub async fn start(
        &self,
        service: ManagedService,
        quiet: bool,
    ) -> Result<ProcessInfo, FullChainError> {
        let mut g = self.inner.lock().await;
        if let Some(entry) = g.get_mut(&service.name) {
            let alive = entry
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .is_none();
            if alive {
                return Ok(entry.info.clone());
            }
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
        for (k, v) in &service.env {
            cmd.env(k, v.as_str().unwrap_or(&v.to_string()));
        }
        let log_path = if quiet {
            let path = self.config.logs_dir.join(format!("{}.log", service.name));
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
        let child = cmd.spawn().map_err(|e| {
            FullChainError::Unavailable(format!("spawn {} failed: {e}", service.name))
        })?;
        let pid = child.id().unwrap_or(0);
        let info = ProcessInfo {
            name: service.name.clone(),
            pid,
            started_at_s: chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0,
            cmd: service.cmd.clone(),
            log_path,
        };
        self.write_pid_file(&service.name, pid);
        g.insert(
            service.name.clone(),
            RunningEntry {
                info: info.clone(),
                child: Some(child),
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
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let mut started = Vec::new();
        let mut out = HashMap::new();
        for svc in services {
            let info = self.start(svc.clone(), quiet).await?;
            started.push(svc.name.clone());
            if let Some(url) = health_urls.get(&svc.name) {
                if !wait_http_ok(&client, url, health_timeout_s).await {
                    if rollback_on_failure {
                        for name in started.iter().rev() {
                            let _ = self.stop(name, 2.0).await;
                        }
                    }
                    return Err(FullChainError::Unavailable(format!(
                        "health check failed for {}",
                        svc.name
                    )));
                }
            }
            out.insert(svc.name.clone(), info);
        }
        Ok(out)
    }

    pub async fn stop(&self, service_name: &str, timeout_s: f64) -> bool {
        let mut g = self.inner.lock().await;
        let mut child_opt = g.get_mut(service_name).and_then(|e| e.child.take());
        let pid = child_opt
            .as_ref()
            .and_then(|c| c.id())
            .or_else(|| self.read_pid_file(service_name));
        let Some(pid) = pid else {
            self.unlink_pid_file(service_name);
            return false;
        };
        signal_pid(pid, false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
        while tokio::time::Instant::now() < deadline {
            let exited = if let Some(c) = child_opt.as_mut() {
                c.try_wait().ok().flatten().is_some()
            } else {
                !pid_exists(pid)
            };
            if exited || !pid_exists(pid) {
                self.unlink_pid_file(service_name);
                g.remove(service_name);
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if let Some(c) = child_opt.as_mut() {
            let _ = c.start_kill();
        }
        signal_pid(pid, true);
        self.unlink_pid_file(service_name);
        g.remove(service_name);
        true
    }

    pub async fn stop_all(&self) {
        let names = self.status().await.into_keys().collect::<Vec<_>>();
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
        self.stop_all().await;
        self.start_group(services, quiet, health_urls, health_timeout_s, true)
            .await
    }
}

async fn wait_http_ok(client: &reqwest::Client, url: &str, timeout_s: f64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(url).send().await {
            if resp.status().is_success() {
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
        libc_kill(pid as i32, 0) == 0
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn signal_pid(pid: u32, force: bool) {
    #[cfg(unix)]
    unsafe {
        libc_kill(pid as i32, if force { 9 } else { 15 });
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, force);
    }
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
