use std::cell::RefCell;

use super::*;

#[test]
fn validate_portmap_form_rejects_port_zero_and_bad_addr_or_name() {
    assert!(validate_portmap_form("web", "0", "127.0.0.1", "80").is_err());
    assert!(validate_portmap_form("web", "8080", "127.0.0.1", "0").is_err());
    assert!(validate_portmap_form("web", "99999", "127.0.0.1", "80").is_err());
    assert!(validate_portmap_form("web", "8080", "127.0.0.1 bad", "80").is_err());
    let long_name = "a".repeat(65);
    assert!(validate_portmap_form(&long_name, "8080", "127.0.0.1", "80").is_err());

    let (name, lp, addr, tp) =
        validate_portmap_form("", " 8080 ", "", " 80 ").expect("defaults valid");
    assert_eq!(name, "rule-8080");
    assert_eq!(lp, 8080);
    assert_eq!(addr, "127.0.0.1");
    assert_eq!(tp, 80);
}

#[test]
fn restore_saved_portmaps_dedups_and_pauses_conflicting_local_port() {
    struct StubOps {
        rules: RefCell<Vec<PortMapRuleSnapshot>>,
        conflict_port: u16,
        next_id: RefCell<u64>,
    }

    impl PortMapRestoreOps for StubOps {
        fn list_rules(&self) -> Vec<PortMapRuleSnapshot> {
            self.rules.borrow().clone()
        }

        fn add_rule_with_enabled(
            &self,
            name: String,
            local_port: u16,
            target_addr: String,
            target_port: u16,
            enabled: bool,
        ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String> {
            let mut id_ref = self.next_id.borrow_mut();
            let id = *id_ref;
            *id_ref += 1;
            let is_conflict = enabled && local_port == self.conflict_port;
            let snap = PortMapRuleSnapshot {
                id,
                name,
                local_port,
                target_addr,
                target_port,
                enabled,
                status: if is_conflict {
                    PortMapStatus::Fail
                } else {
                    PortMapStatus::Ok
                },
                active_conns: 0,
                bytes_tx: 0,
                bytes_rx: 0,
                error: is_conflict.then(|| "address already in use".to_string()),
            };
            self.rules.borrow_mut().push(snap.clone());
            Ok((snap, self.rules.borrow().clone()))
        }

        fn toggle_rule(
            &self,
            id: u64,
            enabled: bool,
        ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String> {
            let mut rules = self.rules.borrow_mut();
            let rule = rules.iter_mut().find(|r| r.id == id).unwrap();
            rule.enabled = enabled;
            if !enabled {
                rule.status = PortMapStatus::Ok;
            }
            let snap = rule.clone();
            Ok((snap, rules.clone()))
        }
    }

    let ops = StubOps {
        rules: RefCell::new(vec![PortMapRuleSnapshot {
            id: 1,
            name: "existing".into(),
            local_port: 3000,
            target_addr: "127.0.0.1".into(),
            target_port: 3000,
            enabled: true,
            status: PortMapStatus::Ok,
            active_conns: 0,
            bytes_tx: 0,
            bytes_rx: 0,
            error: None,
        }]),
        conflict_port: 8080,
        next_id: RefCell::new(2),
    };

    let saved = vec![
        SavedPortMapRule {
            name: "existing".into(),
            local_port: 3000,
            target_addr: "127.0.0.1".into(),
            target_port: 3000,
            enabled: true,
        },
        SavedPortMapRule {
            name: "web".into(),
            local_port: 8080,
            target_addr: "127.0.0.1".into(),
            target_port: 80,
            enabled: true,
        },
        SavedPortMapRule {
            name: "ssh".into(),
            local_port: 2222,
            target_addr: "127.0.0.1".into(),
            target_port: 22,
            enabled: false,
        },
        // saved 列表自身包含重复项也必须去重
        SavedPortMapRule {
            name: "ssh".into(),
            local_port: 2222,
            target_addr: "127.0.0.1".into(),
            target_port: 22,
            enabled: false,
        },
    ];

    let conflicts = restore_saved_portmaps_into_tools(&ops, &saved);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].0, 8080);
    assert_eq!(conflicts[0].1, "web");

    let all = ops.list_rules();
    assert_eq!(all.len(), 3, "existing rule must not be duplicated");
    let web = all.iter().find(|r| r.name == "web").unwrap();
    assert!(!web.enabled, "conflicting rule must be auto-paused");
    let ssh = all.iter().find(|r| r.name == "ssh").unwrap();
    assert!(!ssh.enabled);
}
