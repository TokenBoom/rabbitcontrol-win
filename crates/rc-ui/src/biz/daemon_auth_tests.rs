use super::*;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rc-ui-daemon-auth-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn reconcile_promotes_handoff_when_service_not_installed() {
    let dir = temp_dir("promote-not-installed");
    let auth = dir.join("auth.json");
    let staging = dir.join("auth.json.handoff");
    let marker = dir.join("daemon-managed.json");
    std::fs::write(&staging, br#"{"user_id":"u1"}"#).unwrap();
    std::fs::write(&marker, br#"{"owner_sid":"S-1"}"#).unwrap();

    let err = DaemonAuthError::NotRunning;
    reconcile_startup_files(
        &auth,
        &staging,
        &marker,
        Err(&err),
        Some(ServicePresence::NotInstalled),
    );

    assert!(
        auth.exists(),
        "handoff staging should be promoted to auth.json"
    );
    assert!(!staging.exists());
    assert!(
        !marker.exists(),
        "managed marker should be removed on promotion"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_removes_staging_when_daemon_still_bound_self() {
    let dir = temp_dir("cleanup-bound-self");
    let auth = dir.join("auth.json");
    let staging = dir.join("auth.json.handoff");
    let marker = dir.join("daemon-managed.json");
    std::fs::write(&staging, br#"{"user_id":"u1"}"#).unwrap();
    std::fs::write(&marker, br#"{"owner_sid":"S-1"}"#).unwrap();

    let st = BindingStatus {
        state: BindingState::BoundSelf,
        ..Default::default()
    };
    reconcile_startup_files(&auth, &staging, &marker, Ok(&st), None);

    assert!(!auth.exists());
    assert!(!staging.exists());
    assert!(marker.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_keeps_staging_when_service_installed_but_temporarily_stopped() {
    let dir = temp_dir("keep-when-present");
    let auth = dir.join("auth.json");
    let staging = dir.join("auth.json.handoff");
    let marker = dir.join("daemon-managed.json");
    std::fs::write(&staging, br#"{"user_id":"u1"}"#).unwrap();
    std::fs::write(&marker, br#"{"owner_sid":"S-1"}"#).unwrap();

    let err = DaemonAuthError::NotRunning;
    reconcile_startup_files(
        &auth,
        &staging,
        &marker,
        Err(&err),
        Some(ServicePresence::Present),
    );

    assert!(!auth.exists());
    assert!(
        staging.exists(),
        "must not promote when service is still installed"
    );
    assert!(marker.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_clears_stale_marker_on_unbound_or_other_user() {
    let dir = temp_dir("stale-marker");
    let auth = dir.join("auth.json");
    let staging = dir.join("auth.json.handoff");
    let marker = dir.join("daemon-managed.json");
    std::fs::write(&marker, br#"{"owner_sid":"S-1"}"#).unwrap();

    let st = BindingStatus {
        state: BindingState::BoundOtherUser,
        ..Default::default()
    };
    reconcile_startup_files(&auth, &staging, &marker, Ok(&st), None);

    assert!(!marker.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
