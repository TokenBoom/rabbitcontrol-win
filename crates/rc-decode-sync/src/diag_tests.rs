use super::*;

#[test]
fn log_due_policy() {
    assert_eq!(log_due(0), LogDue::No);
    for n in 1..=10 {
        assert_eq!(log_due(n), LogDue::Info);
    }
    assert_eq!(log_due(11), LogDue::No);
    assert_eq!(log_due(99), LogDue::No);
    assert_eq!(log_due(100), LogDue::Debug);
    assert_eq!(log_due(101), LogDue::No);
    assert_eq!(log_due(300), LogDue::Debug);
}
