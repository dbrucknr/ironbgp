## 2026-11-28 (pathvector-session: intermittent timer-scheduler test)

`every_overdue_timer_is_serviced_within_a_bounded_number_of_turns` failed now
and then, on any branch. It allowed `2 * Timer::ALL.len()` calls, one too few:
a timer re-armed with a zero interval can tie with a timer that falls due at
the same instant, and goes ahead of it once if declared earlier. The bound is
now `2 * Timer::ALL.len() + 1`, and
`a_zero_interval_rearm_can_delay_an_overdue_timer_by_one_turn` pins the input
that failed in CI and shows the bound is reached. The scheduler's behaviour is
unchanged.
