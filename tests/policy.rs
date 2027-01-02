use herdr_idle_inhibitor::{model::*, policy::Policy};

fn server(status: &str, now: u64) -> ServerObservation {
    let mut s = ServerObservation::default();
    s.commit(
        vec![Agent {
            terminal_id: "t1".into(),
            agent_status: status.into(),
            labels: Default::default(),
        }],
        now,
    )
    .unwrap();
    s
}
fn view(servers: &[ServerObservation], now: u64) -> Observation {
    aggregate(servers.iter(), true, now)
}
fn decide_with_delay(
    p: &mut Policy,
    servers: &mut [ServerObservation],
    now: u64,
    release_secs: u64,
) -> herdr_idle_inhibitor::policy::Decision {
    p.evaluate(
        &view(servers, now),
        servers,
        now,
        false,
        true,
        true,
        release_secs,
    )
}
fn decide(
    p: &mut Policy,
    servers: &mut [ServerObservation],
    now: u64,
) -> herdr_idle_inhibitor::policy::Decision {
    decide_with_delay(p, servers, now, 5)
}

#[test]
fn cold_unknown_cannot_acquire_or_start_grace() {
    let mut p = Policy::default();
    let o = aggregate([].iter(), false, 0);
    assert_eq!(o.work, Work::Unknown);
    assert!(!p.evaluate(&o, &mut [], 0, false, true, false, 5).desired);
}
#[test]
fn release_deadline_does_not_slide_and_new_work_cancels_it() {
    let mut p = Policy::default();
    let mut s = server("working", 0);
    assert!(
        p.evaluate(
            &view(std::slice::from_ref(&s), 0),
            std::slice::from_mut(&mut s),
            0,
            false,
            true,
            false,
            5
        )
        .desired
    );
    s.commit(vec![], 1000).unwrap();
    assert_eq!(
        decide(&mut p, std::slice::from_mut(&mut s), 1000).release_in_ms,
        Some(5000)
    );
    assert_eq!(
        decide(&mut p, std::slice::from_mut(&mut s), 4000).release_in_ms,
        Some(2000)
    );
    assert!(!decide(&mut p, std::slice::from_mut(&mut s), 6000).desired);
    s.commit(
        vec![Agent {
            terminal_id: "t1".into(),
            agent_status: "working".into(),
            labels: Default::default(),
        }],
        7000,
    )
    .unwrap();
    assert!(decide(&mut p, std::slice::from_mut(&mut s), 7000).desired);
}
#[test]
fn failure_retains_existing_resource_only_without_renewal() {
    let mut p = Policy::default();
    let mut s = server("working", 0);
    decide(&mut p, std::slice::from_mut(&mut s), 0);
    s.fail();
    for now in [1000, 10000, 29999] {
        let d = decide(&mut p, std::slice::from_mut(&mut s), now);
        assert_eq!(d.reason, "observation_grace");
        assert_eq!(d.retention_remaining_ms, Some(30000 - now));
    }
    assert!(!decide(&mut p, std::slice::from_mut(&mut s), 30000).desired);
    assert!(
        !p.evaluate(
            &view(std::slice::from_ref(&s), 1000),
            std::slice::from_mut(&mut s),
            1000,
            false,
            true,
            false,
            5
        )
        .desired
    );
}
#[test]
fn completed_work_cannot_be_resurrected_by_an_error() {
    let mut p = Policy::default();
    let mut s = server("working", 0);
    decide(&mut p, std::slice::from_mut(&mut s), 0);
    s.commit(vec![], 1000).unwrap();
    decide(&mut p, std::slice::from_mut(&mut s), 1000);
    s.fail();
    assert!(!decide(&mut p, std::slice::from_mut(&mut s), 6000).desired);
}
#[test]
fn aggregate_is_server_scoped_and_unknown_is_not_idle() {
    let a = server("working", 0);
    let b = server("working", 0);
    assert_eq!(view(&[a.clone(), b], 0).working_agents_observed, Some(2));
    let c = server("future_status", 0);
    let o = view(&[a, c], 0);
    assert_eq!(o.work, Work::Working);
    assert!(!o.complete);
    assert_eq!(view(&[server("blocked", 0)], 0).work, Work::None);
    assert_eq!(view(&[server("unknown", 0)], 0).work, Work::Unknown);
    assert_eq!(view(&[server("working", 0)], 6001).work, Work::Unknown);
}
#[test]
fn conflicting_projection_is_atomic_and_valid_duplicate_counts_once() {
    let mut s = server("idle", 0);
    let a = Agent {
        terminal_id: "t".into(),
        agent_status: "working".into(),
        labels: Default::default(),
    };
    s.commit(vec![a.clone(), a.clone()], 1).unwrap();
    assert_eq!(
        view(std::slice::from_ref(&s), 1).working_agents_observed,
        Some(1)
    );
    let mut b = a.clone();
    b.agent_status = "idle".into();
    assert!(s.commit(vec![a, b], 2).is_err());
    assert_eq!(s.snapshot_at, Some(1));
}
#[test]
fn pause_and_retained_eligibility_cannot_authorize_acquisition() {
    let mut p = Policy::default();
    let mut s = server("working", 0);
    let o = view(std::slice::from_ref(&s), 0);
    assert_eq!(
        p.evaluate(&o, std::slice::from_mut(&mut s), 0, true, true, true, 5)
            .reason,
        "paused"
    );
    assert!(!p.evaluate(&o, &mut [s], 0, false, false, false, 5).desired);
}
proptest::proptest! {
    #[test]
    fn unknown_without_ownership_never_acquires(now in 0u64..1_000_000) {
        let mut p=Policy::default(); let mut s=server("working",0); s.fail();
        let d=p.evaluate(&view(std::slice::from_ref(&s),now), &mut [s],now,false,true,false,5);
        proptest::prop_assert!(!d.desired);
    }
}

#[test]
fn unrelated_completion_cannot_extend_an_unknown_servers_retention() {
    for (resume_at, release_secs) in [(30_000, 5), (120_000, 5), (30_000, 60), (120_000, 60)] {
        let mut p = Policy::default();
        let mut servers = [server("working", 0), server("working", 0)];
        decide(&mut p, &mut servers, 0);
        servers[0].commit(vec![], 1000).unwrap();
        servers[1].fail();
        assert!(decide_with_delay(&mut p, &mut servers, 1000, release_secs).desired);
        let d = decide_with_delay(&mut p, &mut servers, resume_at, release_secs);
        assert!(!d.desired);
        assert_eq!(d.release_in_ms, None);
    }
}

#[test]
fn expired_unknown_in_same_server_cannot_hide_confirmed_last_work_end() {
    let agents = |status: &str| {
        vec![
            Agent {
                terminal_id: "a".into(),
                agent_status: status.into(),
                labels: Default::default(),
            },
            Agent {
                terminal_id: "b".into(),
                agent_status: "unknown".into(),
                labels: Default::default(),
            },
        ]
    };
    let mut s = ServerObservation::default();
    s.commit(
        vec![
            Agent {
                terminal_id: "a".into(),
                agent_status: "working".into(),
                labels: Default::default(),
            },
            Agent {
                terminal_id: "b".into(),
                agent_status: "working".into(),
                labels: Default::default(),
            },
        ],
        0,
    )
    .unwrap();
    let mut p = Policy::default();
    decide(&mut p, std::slice::from_mut(&mut s), 0);
    for now in (2000..=40000).step_by(2000) {
        s.commit(agents("working"), now).unwrap();
        decide(&mut p, std::slice::from_mut(&mut s), now);
    }
    s.commit(agents("idle"), 41000).unwrap();
    let d = decide(&mut p, std::slice::from_mut(&mut s), 41000);
    assert_eq!(d.reason, "release_grace");
    assert_eq!(d.release_in_ms, Some(5000));
}
#[test]
fn simultaneous_completions_start_grace_after_the_last_reply() {
    for (first_index, last_at) in [(0, 1000), (1, 1000), (0, 1001), (1, 1001)] {
        let mut p = Policy::default();
        let mut servers = [server("working", 0), server("working", 0)];
        assert!(decide(&mut p, &mut servers, 0).desired);

        servers[first_index].commit(vec![], 1000).unwrap();
        let first = decide(&mut p, &mut servers, 1000);
        assert_eq!(first.reason, "working");
        assert!(first.desired);

        servers[1 - first_index].commit(vec![], last_at).unwrap();
        let final_decision = decide(&mut p, &mut servers, last_at);
        assert_eq!(final_decision.reason, "release_grace");
        assert_eq!(final_decision.release_in_ms, Some(5000));
        assert_eq!(
            decide(&mut p, &mut servers, last_at + 4999).release_in_ms,
            Some(1)
        );
        assert!(!decide(&mut p, &mut servers, last_at + 5000).desired);
    }
}

#[test]
fn new_work_cancels_the_previous_end_even_in_the_same_millisecond() {
    let mut p = Policy::default();
    let mut servers = [server("working", 0)];
    assert!(decide(&mut p, &mut servers, 0).desired);
    servers[0].commit(vec![], 1000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).reason, "release_grace");
    servers[0]
        .commit(
            vec![Agent {
                terminal_id: "t1".into(),
                agent_status: "working".into(),
                labels: Default::default(),
            }],
            1000,
        )
        .unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).reason, "working");
    servers[0].commit(vec![], 1000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).release_in_ms, Some(5000));
}

#[test]
fn an_earlier_interval_cannot_support_a_same_millisecond_end_after_withdrawal() {
    for withdrawn in [0, 1] {
        let mut p = Policy::default();
        let mut servers = [server("working", 0), server("idle", 0)];
        assert_eq!(decide(&mut p, &mut servers, 0).reason, "working");
        servers[0].commit(vec![], 1000).unwrap();
        assert_eq!(decide(&mut p, &mut servers, 1000).release_in_ms, Some(5000));

        // The second period starts and finishes on the same clock tick as
        // the first end. Only the second server can justify this new delay.
        servers[1] = server("working", 1000);
        assert_eq!(decide(&mut p, &mut servers, 1000).reason, "working");
        servers[1].commit(vec![], 1000).unwrap();
        assert_eq!(decide(&mut p, &mut servers, 1000).release_in_ms, Some(5000));
        let remaining = std::slice::from_mut(&mut servers[1 - withdrawn]);
        assert_eq!(
            decide(&mut p, remaining, 1002).release_in_ms,
            (withdrawn == 0).then_some(4998),
            "withdrawn server {withdrawn}"
        );
    }
}

#[test]
fn ending_work_by_withdrawal_closes_the_interval_before_native_release() {
    let mut p = Policy::default();
    let mut servers = [
        server("working", 0),
        server("idle", 0),
        server("working", 0),
    ];
    assert_eq!(decide(&mut p, &mut servers, 0).reason, "working");
    servers[0].commit(vec![], 1000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).reason, "working");
    assert_eq!(decide(&mut p, &mut servers[..2], 1000).reason, "no_work");

    // The outstanding release doesn't make the next work part of the old interval.
    servers[1] = server("working", 1000);
    assert_eq!(decide(&mut p, &mut servers[..2], 1000).reason, "working");
    servers[1].commit(vec![], 1000).unwrap();
    assert_eq!(
        decide(&mut p, &mut servers[..2], 1000).release_in_ms,
        Some(5000)
    );
    assert_eq!(decide(&mut p, &mut servers[..1], 1002).release_in_ms, None);
}

#[test]
fn a_new_completion_at_the_same_instant_as_a_withdrawal_is_not_lost() {
    let mut p = Policy::default();
    let mut servers = [server("working", 0), server("working", 0)];
    assert!(decide(&mut p, &mut servers, 0).desired);
    servers[0].commit(vec![], 1000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).reason, "working");
    assert_eq!(decide(&mut p, &mut servers[1..], 1000).reason, "working");
    servers[1].commit(vec![], 1000).unwrap();
    assert_eq!(
        decide(&mut p, &mut servers[1..], 1000).release_in_ms,
        Some(5000)
    );
}

#[test]
fn a_tied_completion_still_has_a_source_after_only_one_peer_leaves() {
    let mut p = Policy::default();
    let mut servers = [server("working", 0), server("working", 0)];
    assert!(decide(&mut p, &mut servers, 0).desired);
    for i in 0..2 {
        servers[i].commit(vec![], 1000).unwrap();
        decide(&mut p, &mut servers, 1000);
    }
    assert_eq!(
        decide(&mut p, &mut servers[1..], 1001).release_in_ms,
        Some(4999)
    );
    assert!(!decide(&mut p, &mut [], 1002).desired);
}

#[test]
fn removal_cannot_rewind_or_reduce_the_latest_completion() {
    let mut p = Policy::default();
    let mut servers = [
        server("working", 0),
        server("working", 0),
        server("working", 0),
    ];
    assert!(decide(&mut p, &mut servers, 0).desired);
    servers[0].commit(vec![], 1000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).reason, "working");
    servers[1].commit(vec![], 2000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 2000).reason, "working");
    let older = decide(&mut p, &mut servers[..1], 2001);
    assert_eq!(older.reason, "no_work");
    assert!(!older.desired);

    let mut p = Policy::default();
    let mut servers = [
        server("working", 0),
        server("working", 0),
        server("working", 0),
    ];
    assert!(decide(&mut p, &mut servers, 0).desired);
    servers[0].commit(vec![], 1000).unwrap();
    servers[1].commit(vec![], 1000).unwrap();
    assert_eq!(decide(&mut p, &mut servers, 1000).reason, "working");
    let fewer = decide(&mut p, &mut servers[..1], 1001);
    assert_eq!(fewer.reason, "no_work");
    assert!(!fewer.desired);
}
#[test]
fn zero_and_maximum_release_delays_keep_exact_boundaries() {
    for delay in [0, 60] {
        let mut p = Policy::default();
        let mut servers = [server("working", 0)];
        assert!(decide_with_delay(&mut p, &mut servers, 0, delay).desired);
        servers[0].commit(vec![], 1000).unwrap();
        let first = decide_with_delay(&mut p, &mut servers, 1000, delay);
        assert_eq!(first.desired, delay != 0);
        assert_eq!(first.release_in_ms, (delay != 0).then_some(delay * 1000));
        if delay > 0 {
            let before = 1000 + delay * 1000 - 1;
            assert!(decide_with_delay(&mut p, &mut servers, before, delay).desired);
            assert!(!decide_with_delay(&mut p, &mut servers, before + 1, delay).desired);
        }
    }
}
