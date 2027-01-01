#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{LazyLock, RwLock};

const DEFAULT_MAPPINGS: [(&str, &str); 15] = [
    ("管理风格", "work_decision_making_style"),
    ("沟通风格", "communication_style"),
    ("会议风格", "meeting_time_preference"),
    ("风险管理", "risk_management"),
    ("工作风格", "work_decision_making_style"),
    ("决策风格", "work_decision_making_style"),
    ("management_style", "work_decision_making_style"),
    ("communication_style", "communication_style"),
    ("meeting_style", "meeting_time_preference"),
    ("meeting_preference", "meeting_time_preference"),
    ("risk_management", "risk_management"),
    ("risk_management_style", "risk_management"),
    ("decision_making", "work_decision_making_style"),
    ("work_style", "work_decision_making_style"),
    ("leadership_style", "work_decision_making_style"),
];

static KEY_MAPPING: LazyLock<RwLock<BTreeMap<String, String>>> = LazyLock::new(|| {
    RwLock::new(
        DEFAULT_MAPPINGS
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    )
});

pub fn resolve_key(user_key: &str) -> String {
    KEY_MAPPING
        .read()
        .map(|m| {
            m.get(user_key)
                .cloned()
                .unwrap_or_else(|| user_key.to_string())
        })
        .unwrap_or_else(|_| user_key.to_string())
}

pub fn add_mapping(user_key: &str, db_key: &str) {
    if let Ok(mut m) = KEY_MAPPING.write() {
        m.insert(user_key.to_string(), db_key.to_string());
    }
}

pub fn get_all_mappings() -> BTreeMap<String, String> {
    KEY_MAPPING.read().map(|m| m.clone()).unwrap_or_else(|_| {
        DEFAULT_MAPPINGS
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_chinese_key() {
        assert_eq!(resolve_key("管理风格"), "work_decision_making_style");
        assert_eq!(resolve_key("沟通风格"), "communication_style");
        assert_eq!(resolve_key("会议风格"), "meeting_time_preference");
        assert_eq!(resolve_key("风险管理"), "risk_management");
    }

    #[test]
    fn test_resolve_english_key() {
        assert_eq!(
            resolve_key("management_style"),
            "work_decision_making_style"
        );
        assert_eq!(resolve_key("communication_style"), "communication_style");
        assert_eq!(resolve_key("meeting_style"), "meeting_time_preference");
        assert_eq!(resolve_key("risk_management"), "risk_management");
    }

    #[test]
    fn test_resolve_unknown_key() {
        assert_eq!(resolve_key("unknown_key"), "unknown_key");
        assert_eq!(resolve_key("random"), "random");
        assert_eq!(resolve_key("Management_Style"), "Management_Style");
    }

    #[test]
    fn test_add_mapping() {
        add_mapping("test_key", "db_test_key");
        assert_eq!(resolve_key("test_key"), "db_test_key");
    }

    #[test]
    fn test_get_all_mappings() {
        let mappings = get_all_mappings();
        assert!(mappings.len() >= DEFAULT_MAPPINGS.len());
        assert!(mappings.contains_key("管理风格"));
        assert!(mappings.contains_key("management_style"));
    }

    #[test]
    fn test_mapping_immutability() {
        let mut mappings1 = get_all_mappings();
        let mappings2 = get_all_mappings();
        mappings1.insert("new_key".to_string(), "new_value".to_string());
        assert!(!mappings2.contains_key("new_key"));
        assert!(!resolve_key("new_key").eq("new_value"));
    }
}
