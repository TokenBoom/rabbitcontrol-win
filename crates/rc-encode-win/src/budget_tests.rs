use super::*;

#[test]
fn primary_always_acquires_while_window_respects_limit() {
    let budget = Arc::new(SessionBudget::new(2));
    let p0 = budget
        .try_acquire(SessionPriority::PrimaryDesktop)
        .expect("primary");
    let w1 = budget
        .try_acquire(SessionPriority::WindowMode)
        .expect("window 1");
    assert!(
        budget.try_acquire(SessionPriority::WindowMode).is_none(),
        "window 2 exceeds limit 2"
    );
    let p1 = budget
        .try_acquire(SessionPriority::PrimaryDesktop)
        .expect("primary 2");
    assert_eq!(budget.active_count(), 3);

    drop(p1);
    drop(w1);
    assert_eq!(budget.active_count(), 1);
    let w2 = budget
        .try_acquire(SessionPriority::WindowMode)
        .expect("window slot recovered");
    drop(w2);
    drop(p0);
    assert_eq!(budget.active_count(), 0);
}

#[test]
fn reject_for_driver_limit_avoids_off_by_one_storm() {
    let budget = Arc::new(SessionBudget::new(6));
    let p0 = budget
        .try_acquire(SessionPriority::PrimaryDesktop)
        .expect("p0");
    let w1 = budget.try_acquire(SessionPriority::WindowMode).expect("w1");
    let w2 = budget.try_acquire(SessionPriority::WindowMode).expect("w2");
    // 第 4 路窗口占槽后撞驱动 3 路硬上限
    let w3_failed = budget.try_acquire(SessionPriority::WindowMode).expect("w3");
    assert_eq!(budget.active_count(), 4);

    w3_failed.reject_for_driver_limit();
    // 归还失败槽后真实活跃数为 3，effective_limit 精准收紧到 3（而非 4）
    assert_eq!(budget.active_count(), 3);
    assert_eq!(budget.effective_limit(), 3);
    // 后续窗口申请立即返回 None，彻底止住限流失败风暴
    assert!(budget.try_acquire(SessionPriority::WindowMode).is_none());

    budget.reset_effective_limit();
    assert_eq!(budget.effective_limit(), 6);
    drop(w2);
    drop(w1);
    drop(p0);
    assert_eq!(budget.active_count(), 0);
}

#[test]
fn per_luid_budgets_are_strictly_isolated() {
    let b1 = SessionBudget::for_luid(0x1111_0001);
    let b2 = SessionBudget::for_luid(0x2222_0002);
    let p1 = b1.try_acquire(SessionPriority::PrimaryDesktop).expect("p1");
    let w1 = b1.try_acquire(SessionPriority::WindowMode).expect("w1");
    w1.reject_for_driver_limit();
    assert_eq!(b1.effective_limit(), 1);
    assert_eq!(
        b2.effective_limit(),
        SessionBudget::DEFAULT_HW_LIMIT,
        "收紧卡 A 上限绝不污染卡 B 配额"
    );
    drop(p1);
}
