//! Feature flags from `agent_memory_framework/feature_flags.py`.

/// Python `_env_flag(name, default)`:
/// truthy `1,true,yes,on`; falsy `0,false,no,off`; anything else falls back to `default`.
pub fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

pub fn enable_parallel(default: bool) -> bool {
    env_flag("AGENT_MEMORY_ENABLE_PARALLEL", default)
}

pub fn enable_scoping(default: bool) -> bool {
    env_flag("AGENT_MEMORY_ENABLE_SCOPING", default)
}

pub fn parallel_workers(default: Option<usize>) -> Option<usize> {
    let raw = match std::env::var("AGENT_MEMORY_PARALLEL_WORKERS") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return default,
    };
    match raw.trim().parse::<i64>() {
        Ok(n) if n > 0 => Some(n as usize),
        _ => default,
    }
}

/// `AGENT_MEMORY_ENABLE_SCOPING` with Python default `True`.
pub fn memory_scoping_enabled() -> bool {
    enable_scoping(true)
}

/// Guard mirroring `MemoryServiceStore` refusal when scoping is disabled.
pub fn ensure_memory_scoping_enabled(action: &str) -> anyhow::Result<()> {
    if !memory_scoping_enabled() {
        anyhow::bail!(
            "Memory scoping is disabled (AGENT_MEMORY_ENABLE_SCOPING=0). Refusing to {action} to avoid cross-tenant/workspace leakage. Set AGENT_MEMORY_ENABLE_SCOPING=1 to re-enable."
        );
    }
    Ok(())
}

/// Resolve default `user_id` / `agent_id` / `trace_id` per `factory.py:106-111`.
pub fn default_user_id(config_user_id: Option<&str>) -> String {
    config_user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("USER_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "user_default".into())
}

pub fn default_agent_id(config_agent_id: Option<&str>, fallback_class_name: &str) -> String {
    config_agent_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("AGENT_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| fallback_class_name.to_string())
}

pub fn default_trace_id() -> Option<String> {
    std::env::var("TRACE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }
    impl EnvGuard {
        fn new(keys: &[&'static str]) -> Self {
            let mut saved = Vec::new();
            for &k in keys {
                saved.push((k, std::env::var(k).ok()));
                std::env::remove_var(k);
            }
            Self { saved }
        }
        fn set(&self, k: &str, v: &str) {
            std::env::set_var(k, v);
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn feature_flags_defaults() {
        let _l = crate::test_env_lock().blocking_lock();
        let _env = EnvGuard::new(&[
            "AGENT_MEMORY_ENABLE_PARALLEL",
            "AGENT_MEMORY_ENABLE_SCOPING",
            "AGENT_MEMORY_PARALLEL_WORKERS",
        ]);
        assert!(enable_parallel(true));
        assert!(enable_scoping(true));
        assert_eq!(parallel_workers(None), None);
        assert!(memory_scoping_enabled());
        assert!(ensure_memory_scoping_enabled("store").is_ok());
    }

    #[test]
    fn feature_flags_parse_and_scoping_guard() {
        let _l = crate::test_env_lock().blocking_lock();
        let env = EnvGuard::new(&[
            "AGENT_MEMORY_ENABLE_PARALLEL",
            "AGENT_MEMORY_ENABLE_SCOPING",
            "AGENT_MEMORY_PARALLEL_WORKERS",
        ]);
        env.set("AGENT_MEMORY_ENABLE_PARALLEL", "0");
        env.set("AGENT_MEMORY_ENABLE_SCOPING", "false");
        env.set("AGENT_MEMORY_PARALLEL_WORKERS", "3");
        assert!(!enable_parallel(true));
        assert!(!enable_scoping(true));
        assert_eq!(parallel_workers(None), Some(3));
        assert!(ensure_memory_scoping_enabled("retrieve").is_err());
        let err = ensure_memory_scoping_enabled("store")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Memory scoping is disabled"));
        for s in ["OFF", "no", "False", " 0 "] {
            env.set("AGENT_MEMORY_ENABLE_PARALLEL", s);
            assert!(!enable_parallel(true));
        }
        env.set("AGENT_MEMORY_ENABLE_PARALLEL", "unknown-value");
        assert!(enable_parallel(true));
        drop(env);
    }

    #[test]
    fn parallel_workers_invalid_values_fall_back() {
        let _l = crate::test_env_lock().blocking_lock();
        let env = EnvGuard::new(&["AGENT_MEMORY_PARALLEL_WORKERS"]);
        for bad in ["0", "-1", "nope", "  "] {
            env.set("AGENT_MEMORY_PARALLEL_WORKERS", bad);
            assert_eq!(parallel_workers(None), None);
            assert_eq!(parallel_workers(Some(4)), Some(4));
        }
        drop(env);
    }

    #[test]
    fn factory_env_fallbacks_for_user_agent_trace() {
        let _l = crate::test_env_lock().blocking_lock();
        let env = EnvGuard::new(&["USER_ID", "AGENT_ID", "TRACE_ID"]);
        assert_eq!(default_user_id(None), "user_default");
        assert_eq!(default_agent_id(None, "MyAgent"), "MyAgent");
        assert_eq!(default_trace_id(), None);
        env.set("USER_ID", "u_env");
        env.set("AGENT_ID", "a_env");
        env.set("TRACE_ID", "trace_env");
        assert_eq!(default_user_id(None), "u_env");
        assert_eq!(default_agent_id(None, "MyAgent"), "a_env");
        assert_eq!(default_agent_id(Some("explicit"), "MyAgent"), "explicit");
        assert_eq!(default_trace_id().as_deref(), Some("trace_env"));
        drop(env);
    }
}
