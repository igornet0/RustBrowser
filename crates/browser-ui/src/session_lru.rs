//! LRU selection for live profile Content Processes.

use std::collections::{HashMap, HashSet};

/// Keep the active session plus the most recently used others, up to `cap`.
pub fn select_live_sessions(
    active: &str,
    activity: &HashMap<String, u64>,
    cap: usize,
) -> HashSet<String> {
    let cap = cap.max(1);
    let mut live = HashSet::new();
    live.insert(active.to_string());

    let mut others: Vec<(&String, &u64)> = activity
        .iter()
        .filter(|(key, _)| key.as_str() != active)
        .collect();
    others.sort_by(|(ka, va), (kb, vb)| vb.cmp(va).then_with(|| ka.cmp(kb)));
    for (key, _) in others.into_iter().take(cap.saturating_sub(1)) {
        live.insert(key.clone());
    }
    live
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity(n: usize) -> HashMap<String, u64> {
        (0..n)
            .map(|i| (format!("p{i}"), i as u64))
            .collect()
    }

    #[test]
    fn keeps_active_and_most_recent() {
        let live = select_live_sessions("p3", &activity(20), 5);
        assert_eq!(live.len(), 5);
        assert!(live.contains("p3"));
        assert!(live.contains("p19"));
        assert!(live.contains("p18"));
        assert!(live.contains("p17"));
        assert!(live.contains("p16"));
        assert!(!live.contains("p0"));
    }

    #[test]
    fn active_is_kept_even_without_activity() {
        let mut a = HashMap::new();
        a.insert("old".into(), 100);
        a.insert("older".into(), 90);
        let live = select_live_sessions("active", &a, 2);
        assert!(live.contains("active"));
        assert!(live.contains("old"));
        assert!(!live.contains("older"));
    }

    #[test]
    fn cap_one_only_active() {
        let live = select_live_sessions("p1", &activity(10), 1);
        assert_eq!(live.len(), 1);
        assert!(live.contains("p1"));
    }
}
