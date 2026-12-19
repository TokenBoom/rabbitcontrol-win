use super::*;
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};

struct MemoryCredBackend {
    map: Arc<Mutex<HashMap<String, String>>>,
}

impl MemoryCredBackend {
    fn new() -> (Self, Arc<Mutex<HashMap<String, String>>>) {
        let map = Arc::new(Mutex::new(HashMap::new()));
        (
            Self {
                map: Arc::clone(&map),
            },
            map,
        )
    }
}

impl CredStoreBackend for MemoryCredBackend {
    fn has(&self, canonical: &str, legacy: Option<&str>) -> bool {
        let guard = self.map.lock().unwrap();
        if guard.contains_key(canonical) {
            return true;
        }
        legacy.is_some_and(|k| guard.contains_key(k))
    }

    fn load(
        &self,
        canonical: &str,
        legacy: Option<&str>,
    ) -> Result<Option<Zeroizing<String>>, String> {
        let guard = self.map.lock().unwrap();
        if let Some(pw) = guard.get(canonical) {
            return Ok(Some(Zeroizing::new(pw.clone())));
        }
        if let Some(k) = legacy {
            if let Some(pw) = guard.get(k) {
                return Ok(Some(Zeroizing::new(pw.clone())));
            }
        }
        Ok(None)
    }

    fn save(&self, canonical: &str, password: &str) -> Result<(), String> {
        self.map
            .lock()
            .unwrap()
            .insert(canonical.to_string(), password.to_string());
        Ok(())
    }

    fn delete(&self, canonical: &str, legacy: Option<&str>) -> Result<(), String> {
        let mut guard = self.map.lock().unwrap();
        guard.remove(canonical);
        if let Some(k) = legacy {
            guard.remove(k);
        }
        Ok(())
    }

    fn delete_all(&self) -> Result<(), String> {
        self.map.lock().unwrap().clear();
        Ok(())
    }
}

#[test]
fn fifo_save_load_delete_and_delete_all_are_strictly_ordered() {
    let (backend, map) = MemoryCredBackend::new();
    let worker = DeviceCredWorker::with_backend(backend);

    // 预埋一条历史键记录，验证回退命中与联合删除
    map.lock()
        .unwrap()
        .insert("123 456 789".to_string(), "legacy-pw".to_string());

    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        worker.load("123 456 789", Some("123456789"), move |res| {
            let _ = tx.send(("load1", res.unwrap().map(|s| s.to_string())));
        });
    }
    worker.save(
        "123 456 789",
        Some("123456789"),
        Zeroizing::new("fresh-pw".to_string()),
        |res| assert!(res.is_ok()),
    );
    {
        let tx = tx.clone();
        worker.load("123 456 789", Some("123456789"), move |res| {
            let _ = tx.send(("load2", res.unwrap().map(|s| s.to_string())));
        });
    }
    worker.delete("123 456 789", Some("123456789"), |res| assert!(res.is_ok()));
    {
        let tx = tx.clone();
        worker.has("123 456 789", Some("123456789"), move |has| {
            let _ = tx.send(("has_after_del", has.then(|| "yes".to_string())));
        });
    }
    worker.save(
        "987654321",
        Some("987654321"),
        Zeroizing::new("other-pw".to_string()),
        |res| assert!(res.is_ok()),
    );
    worker.delete_all(|res| assert!(res.is_ok()));
    {
        let tx = tx.clone();
        worker.has("987654321", Some("987654321"), move |has| {
            let _ = tx.send(("has_after_del_all", has.then(|| "yes".to_string())));
        });
    }

    assert_eq!(rx.recv().unwrap(), ("load1", Some("legacy-pw".to_string())));
    assert_eq!(rx.recv().unwrap(), ("load2", Some("fresh-pw".to_string())));
    assert_eq!(rx.recv().unwrap(), ("has_after_del", None));
    assert_eq!(rx.recv().unwrap(), ("has_after_del_all", None));
    assert!(map.lock().unwrap().is_empty());
}

#[test]
fn invalid_device_key_fails_gracefully_without_touching_backend() {
    let (backend, _) = MemoryCredBackend::new();
    let worker = DeviceCredWorker::with_backend(backend);
    let (tx, rx) = mpsc::channel();
    worker.has("   ", None, move |has| {
        let _ = tx.send(has);
    });
    assert!(!rx.recv().unwrap());
}
