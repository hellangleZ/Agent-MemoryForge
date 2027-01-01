use amf_fullchain::{FullChainConfig, FullChainManager, ManagedService};
use serde_json::Map;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static CNT: AtomicU64 = AtomicU64::new(0);
        let n = CNT.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("amf-fc-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &PathBuf {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn svc(name: &str, cmd: &[&str], cwd: PathBuf) -> ManagedService {
    ManagedService {
        name: name.into(),
        cmd: cmd.iter().map(|s| s.to_string()).collect(),
        cwd,
        env: Map::new(),
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    unsafe { c_kill(pid as i32, 0) == 0 }
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn c_kill(pid: i32, sig: i32) -> i32;
}

#[tokio::test]
async fn start_group_rolls_back_on_health_check_failure() {
    let tmp = TempDir::new();
    let cfg = FullChainConfig::from_env(Some(tmp.path().clone()));
    let mgr = FullChainManager::new(cfg);

    let services = vec![
        svc("svc1", &["sleep", "60"], tmp.path().clone()),
        svc("svc2", &["sleep", "60"], tmp.path().clone()),
    ];
    let mut urls = HashMap::new();
    urls.insert("svc2".into(), "http://127.0.0.1:1/never-ready".into());
    let err = mgr
        .start_group(&services, true, &urls, 0.2, true)
        .await
        .expect_err("expected rollback failure");
    assert!(err.to_string().contains("health check failed for svc2"));
    assert!(!tmp.path().join(".runtime/full_chain/svc1.pid").exists());
    assert!(!tmp.path().join(".runtime/full_chain/svc2.pid").exists());
    assert!(mgr.status().await.is_empty());
}

#[tokio::test]
async fn stop_kills_entire_process_group_and_unlinks_pid_file() {
    let tmp = TempDir::new();
    let cfg = FullChainConfig::from_env(Some(tmp.path().clone()));
    let mgr = FullChainManager::new(cfg);
    let marker = tmp.path().join("grandchild.pid");
    let script = format!("sleep 60 & echo $! > {}; wait", marker.display());
    let info = mgr
        .start(
            svc("gateway", &["/bin/sh", "-c", &script], tmp.path().clone()),
            true,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let grandchild: u32 = tokio::fs::read_to_string(&marker)
        .await
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_alive(info.pid));
    assert!(pid_alive(grandchild));
    assert!(mgr.logs_path("gateway").is_some());
    assert!(mgr.logs_path("../../etc/passwd").is_none());
    assert_eq!(
        mgr.known_services(),
        vec!["memory_service", "gateway", "distill_worker"]
    );

    let stopped = mgr.stop("gateway", 2.0).await;
    assert!(stopped);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!pid_alive(info.pid), "parent pid still alive");
    assert!(
        !pid_alive(grandchild),
        "grandchild pid still alive (process leak)"
    );
    assert!(!tmp.path().join(".runtime/full_chain/gateway.pid").exists());
}

#[tokio::test]
async fn status_reports_running_and_cleans_stale_pid_files() {
    let tmp = TempDir::new();
    let mut cfg = FullChainConfig::from_env(Some(tmp.path().clone()));
    cfg.logs_dir = tmp.path().join("logs");
    cfg.pid_dir = tmp.path().join("pids");
    let mgr = FullChainManager::new(cfg);
    std::fs::write(mgr.logs_dir().join("gateway.log"), "l1\nl2\nl3\n").unwrap();
    assert_eq!(
        mgr.logs_path("gateway").unwrap().file_name().unwrap(),
        "gateway.log"
    );
    assert!(mgr.logs_path("nonexistent_service").is_none());

    let info = mgr
        .start(svc("gateway", &["sleep", "30"], tmp.path().clone()), true)
        .await
        .unwrap();
    assert!(info.started_at_s > 0.0);
    let st = mgr.status().await;
    assert_eq!(st.get("gateway").map(|p| p.pid), Some(info.pid));
    assert!(st.get("gateway").unwrap().started_at_s > 0.0);

    let again = mgr
        .start(svc("gateway", &["sleep", "30"], tmp.path().clone()), true)
        .await
        .unwrap();
    assert_eq!(again.pid, info.pid);

    assert!(mgr.stop("gateway", 1.0).await);
    assert!(mgr.status().await.is_empty());
    assert!(!mgr.stop("gateway", 1.0).await);

    std::fs::write(tmp.path().join("pids/memory_service.pid"), "4294967290\n").unwrap();
    let st2 = mgr.status().await;
    assert!(!st2.contains_key("memory_service"));
    assert!(!tmp.path().join("pids/memory_service.pid").exists());
}

#[tokio::test]
async fn stop_rejects_and_removes_dangerous_pid_files_without_signaling() {
    let tmp = TempDir::new();
    let mut cfg = FullChainConfig::from_env(Some(tmp.path().clone()));
    cfg.logs_dir = tmp.path().join("logs");
    cfg.pid_dir = tmp.path().join("pids");
    let mgr = FullChainManager::new(cfg);
    std::fs::create_dir_all(&mgr.config.pid_dir).unwrap();

    let bad_pids = [
        "0".to_string(),
        "1".to_string(),
        "4294967295".to_string(),
        "2147483648".to_string(),
        std::process::id().to_string(),
    ];
    for raw in bad_pids {
        let pid_path = mgr.config.pid_dir.join("gateway.pid");
        std::fs::write(&pid_path, format!("{raw}\n")).unwrap();
        assert!(
            !mgr.stop("gateway", 0.1).await,
            "stop must refuse pid file containing {raw}"
        );
        assert!(!pid_path.exists(), "pid file for {raw} must be cleaned up");
    }

    // status() must also clean unsafe pid files instead of reporting them.
    let pid_path = mgr.config.pid_dir.join("gateway.pid");
    std::fs::write(&pid_path, "1\n").unwrap();
    assert!(!mgr.status().await.contains_key("gateway"));
    assert!(!pid_path.exists());

    // Current process is still alive and untouched.
    assert!(pid_alive(std::process::id()));
}

#[tokio::test]
async fn start_and_stop_own_process_group_still_works() {
    let tmp = TempDir::new();
    let cfg = FullChainConfig::from_env(Some(tmp.path().clone()));
    let mgr = FullChainManager::new(cfg);
    let info = mgr
        .start(
            svc("distill_worker", &["sleep", "60"], tmp.path().clone()),
            true,
        )
        .await
        .unwrap();
    assert!(info.pid > 1);
    assert!(pid_alive(info.pid));
    assert!(mgr.stop("distill_worker", 2.0).await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!pid_alive(info.pid));
}
