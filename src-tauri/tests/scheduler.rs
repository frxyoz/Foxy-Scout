//! Integration tests for the durable PostgreSQL lease scheduler.
//!
//! Compiled only with both `cluster-store` and `cluster-rpc` features enabled.
//! Uses the disposable private PostgreSQL 14 Unix-socket harness provisioned by
//! `scripts/test_index_store.sh` (`FSS_INDEX_STORE_PG` /
//! `FSS_INDEX_STORE_REQUIRED`). Never connects to an ambient database or reads
//! Football Manager saves.
#![cfg(all(feature = "cluster-store", feature = "cluster-rpc"))]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use foxy_scout::compute_rpc::{
    self, proto, ChunkAssembler, MAX_CHUNK_BYTES, PROTOCOL_VERSION,
};
use foxy_scout::index_store;
use foxy_scout::optimizer::{self, Candidate, Engine, Problem, Solution};
use foxy_scout::scheduler::{
    self, Scheduler, MAX_SPLIT_REQUESTS_PER_TASK, SCORE_VERSION,
};
use postgres::{Client, NoTls};

#[path = "support/disposable_pg.rs"]
mod disposable_pg;

fn connection_string() -> Option<String> {
    disposable_pg::connection_string("PostgreSQL scheduler test")
}

fn raw_client() -> Option<Client> {
    let conn = connection_string()?;
    let mut client = disposable_pg::connect(&conn);
    scheduler::migrate(&mut client).expect("migrate scheduler schema");
    Some(client)
}

fn make_scheduler(ttl_ms: u64, max_attempts: u32) -> Option<Scheduler> {
    let client = raw_client()?;
    Some(Scheduler::new(client, ttl_ms, max_attempts).expect("create scheduler"))
}

fn unique(label: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn peer_fp(label: &str) -> String {
    compute_rpc::sha256_hex(label.as_bytes())
}

fn sample_problem(candidate_count: usize) -> Problem {
    let mut candidates = Vec::with_capacity(candidate_count);
    for i in 1..=candidate_count {
        candidates.push(Candidate {
            id: i as u64,
            fee_cents: Some(1_000_000 + (i as u64) * 10_000),
            weekly_cents: Some(10_000 + (i as u64) * 500),
            club_trained: Some(i % 2 == 0),
            association_trained: Some(true),
            scores: vec![Some(50 + (i as i32 % 40)), Some(60 + ((i as i32 * 3) % 35))],
        });
    }
    Problem {
        slots: 2,
        candidates,
        fee_cap: 50_000_000,
        weekly_cap: 500_000,
        min_club: 0,
        min_association: 0,
    }
}

fn reg_req(worker_id: &str, capabilities: Vec<proto::Operation>, capacity: u32) -> proto::RegisterRequest {
    proto::RegisterRequest {
        protocol_version: PROTOCOL_VERSION,
        worker_id: worker_id.to_string(),
        capabilities: capabilities.into_iter().map(|c| c as i32).collect(),
        capacity,
        score_version: SCORE_VERSION,
    }
}

fn acq_req(worker_id: &str, session_id: &str, available_capacity: u32) -> proto::AcquireRequest {
    proto::AcquireRequest {
        protocol_version: PROTOCOL_VERSION,
        session_id: session_id.to_string(),
        worker_id: worker_id.to_string(),
        available_capacity,
    }
}

fn hb_req(
    worker_id: &str,
    session_id: &str,
    leases: Vec<(proto::Lease, u64, u64)>,
) -> proto::HeartbeatRequest {
    proto::HeartbeatRequest {
        protocol_version: PROTOCOL_VERSION,
        session_id: session_id.to_string(),
        worker_id: worker_id.to_string(),
        leases: leases
            .into_iter()
            .map(|(lease, nodes, pruned)| proto::LeaseStatus {
                lease: Some(lease),
                counters: Some(proto::Counters { nodes, pruned }),
            })
            .collect(),
    }
}

fn unwrap_task(resp: proto::AcquireResponse) -> proto::Task {
    match resp.outcome {
        Some(proto::acquire_response::Outcome::Task(task)) => task,
        other => panic!("expected task lease, got {other:?}"),
    }
}

fn unwrap_idle(resp: proto::AcquireResponse) -> u64 {
    match resp.outcome {
        Some(proto::acquire_response::Outcome::IdleBackoffMs(ms)) => ms,
        other => panic!("expected idle backoff, got {other:?}"),
    }
}

/// Clears all scheduler tables so priority/aging/idle-split assertions are not
/// affected by leftover jobs from earlier tests in the same disposable cluster.
fn reset_scheduler_tables() {
    let mut c = raw_client().expect("raw client");
    disposable_pg::truncate_scheduler_tables(&mut c);
}

#[test]
fn migrate_is_idempotent_and_independent_of_index_store_schema() {
    let Some(mut client) = raw_client() else {
        return;
    };
    index_store::migrate(&mut client).expect("migrate index store");
    scheduler::migrate(&mut client).expect("re-run scheduler migrate");
    scheduler::migrate(&mut client).expect("third scheduler migrate");

    let index_version: i32 = client
        .query_one("SELECT max(version) FROM foxy_scout.schema_version", &[])
        .expect("query index schema version")
        .get(0);
    let sched_version: i32 = client
        .query_one(
            "SELECT max(version) FROM foxy_scout.scheduler_schema_version",
            &[],
        )
        .expect("query scheduler schema version")
        .get(0);
    assert_eq!(index_version, index_store::SCHEMA_VERSION);
    assert_eq!(sched_version, scheduler::SCHEDULER_SCHEMA_VERSION);

    // Reject a future scheduler schema version without downgrading.
    let future = scheduler::SCHEDULER_SCHEMA_VERSION + 10;
    client
        .execute(
            "INSERT INTO foxy_scout.scheduler_schema_version (version) VALUES ($1)",
            &[&future],
        )
        .expect("insert future version");
    let err = scheduler::migrate(&mut client).expect_err("must reject newer scheduler schema");
    assert!(err.contains("newer"), "unexpected error: {err}");
    client
        .execute(
            "DELETE FROM foxy_scout.scheduler_schema_version WHERE version = $1",
            &[&future],
        )
        .expect("cleanup future version");
}

#[test]
fn submit_is_idempotent_and_conflicts_on_changed_payload_or_metadata() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let job_id = unique("job-submit");
    let rev = "rev-1";
    let problem = sample_problem(6);

    sched.submit(&job_id, rev, 10, &problem).expect("initial submit");
    sched.submit(&job_id, rev, 10, &problem).expect("identical retry must succeed");

    // Different revision conflicts.
    assert!(sched.submit(&job_id, "rev-2", 10, &problem).is_err());
    // Different priority conflicts.
    assert!(sched.submit(&job_id, rev, 11, &problem).is_err());
    // Different problem payload conflicts.
    let mut changed = problem.clone();
    changed.fee_cap += 1;
    assert!(sched.submit(&job_id, rev, 10, &changed).is_err());

    // Exactly one task row exists and its checkpoint restores cleanly.
    let mut db = raw_client().unwrap();
    let row = db
        .query_one(
            "SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1",
            &[&job_id],
        )
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);

    let cp: (Vec<u8>, String) = db
        .query_one(
            "SELECT checkpoint, checkpoint_digest FROM foxy_scout.scheduler_task WHERE job_id = $1",
            &[&job_id],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    let restored = compute_rpc::decode_checkpoint(&problem, &cp.0, &cp.1)
        .expect("stored initial checkpoint must decode");
    let expected = Engine::new(&problem).unwrap();
    assert_eq!(restored.digest(), expected.digest());
}

#[test]
fn constructor_rejects_invalid_ttl_and_max_attempts() {
    let Some(client) = raw_client() else {
        return;
    };
    assert!(Scheduler::new(client, 100, 3).is_err());
    let client = raw_client().unwrap();
    assert!(Scheduler::new(client, 5_000, 0).is_err());
    let client = raw_client().unwrap();
    assert!(Scheduler::new(client, compute_rpc::MAX_LEASE_TTL_MS + 1, 3).is_err());
}

#[test]
fn forged_peer_and_worker_cert_binding_and_registration_fencing() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let job_id = unique("job-fence");
    let problem = sample_problem(5);
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let worker = unique("w-fence");
    let cert_a = peer_fp("cert-a");
    let cert_b = peer_fp("cert-b");

    // First registration binds worker_id to cert_a.
    let reg1 = sched
        .register(&cert_a, reg_req(&worker, vec![proto::Operation::Optimization], 1))
        .expect("register session 1");
    assert_ne!(reg1.session_id, "");

    // Forged peer cannot register under same worker_id with cert_b.
    assert!(sched
        .register(&cert_b, reg_req(&worker, vec![proto::Operation::Optimization], 1))
        .is_err());

    // Acquire task under session 1.
    let task1 = unwrap_task(
        sched
            .acquire(&cert_a, acq_req(&worker, &reg1.session_id, 1))
            .expect("acquire under session 1"),
    );
    let lease1 = task1.lease.clone().unwrap();
    assert_eq!(lease1.generation, 1);

    // Forged peer cannot heartbeat, acquire, or fetch with session 1.
    assert!(sched
        .heartbeat(&cert_b, hb_req(&worker, &reg1.session_id, vec![(lease1.clone(), 1, 0)]))
        .is_err());
    assert!(sched
        .acquire(&cert_b, acq_req(&worker, &reg1.session_id, 1))
        .is_err());
    assert!(sched
        .fetch(
            &cert_b,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease1.clone()),
                sha256_hex: task1.input.as_ref().unwrap().sha256_hex.clone(),
                offset: 0,
                max_bytes: 1024,
            },
        )
        .is_err());

    // Re-registration with cert_a fences session 1 and immediately requeues task.
    let reg2 = sched
        .register(&cert_a, reg_req(&worker, vec![proto::Operation::Optimization], 1))
        .expect("reregister session 2");
    assert_ne!(reg1.session_id, reg2.session_id);

    // Fenced session 1 is rejected everywhere.
    assert!(sched
        .heartbeat(&cert_a, hb_req(&worker, &reg1.session_id, vec![(lease1.clone(), 2, 0)]))
        .is_err());
    assert!(sched
        .acquire(&cert_a, acq_req(&worker, &reg1.session_id, 1))
        .is_err());
    assert!(sched
        .fetch(
            &cert_a,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease1),
                sha256_hex: task1.input.as_ref().unwrap().sha256_hex.clone(),
                offset: 0,
                max_bytes: 1024,
            },
        )
        .is_err());

    // New session 2 acquires the requeued task with incremented generation.
    let task2 = unwrap_task(
        sched
            .acquire(&cert_a, acq_req(&worker, &reg2.session_id, 1))
            .expect("acquire under session 2"),
    );
    let lease2 = task2.lease.unwrap();
    assert_eq!(lease2.job_id, job_id);
    assert_eq!(lease2.generation, 2);
    assert_eq!(lease2.session_id, reg2.session_id);
}

#[test]
fn non_optimization_worker_cannot_acquire_optimization_task() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    sched.submit(&unique("job-opt"), "rev-1", 5, &sample_problem(5)).unwrap();

    let search_w = unique("w-search");
    let cert_s = peer_fp("cert-search");
    let reg_s = sched
        .register(&cert_s, reg_req(&search_w, vec![proto::Operation::Search], 1))
        .unwrap();
    assert!(unwrap_idle(sched.acquire(&cert_s, acq_req(&search_w, &reg_s.session_id, 1)).unwrap()) > 0);

    let opt_w = unique("w-opt");
    let cert_o = peer_fp("cert-opt");
    let reg_o = sched
        .register(&cert_o, reg_req(&opt_w, vec![proto::Operation::Optimization], 1))
        .unwrap();
    let task = unwrap_task(sched.acquire(&cert_o, acq_req(&opt_w, &reg_o.session_id, 1)).unwrap());
    assert_eq!(task.operation, proto::Operation::Optimization as i32);
}

#[test]
fn two_connections_racing_acquire_and_capacity_enforcement() {
    reset_scheduler_tables();
    let Some(conn) = connection_string() else {
        return;
    };
    let mut setup = Scheduler::new(
        Client::connect(&conn, NoTls).unwrap(),
        5_000,
        3,
    )
    .unwrap();
    scheduler::migrate(&mut raw_client().unwrap()).unwrap();

    // One job, two different workers racing -> exactly one gets the lease.
    let job_id = unique("job-race");
    setup.submit(&job_id, "rev-1", 0, &sample_problem(5)).unwrap();

    let w1 = unique("w-race-1");
    let c1 = peer_fp("race-cert-1");
    let s1 = setup
        .register(&c1, reg_req(&w1, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    let w2 = unique("w-race-2");
    let c2 = peer_fp("race-cert-2");
    let s2 = setup
        .register(&c2, reg_req(&w2, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    let barrier = Arc::new(Barrier::new(2));
    let conn1 = conn.clone();
    let conn2 = conn.clone();
    let b1 = barrier.clone();
    let b2 = barrier;

    let t1 = thread::spawn(move || {
        let mut sc = Scheduler::new(Client::connect(&conn1, NoTls).unwrap(), 5_000, 3).unwrap();
        b1.wait();
        sc.acquire(&c1, acq_req(&w1, &s1, 1)).unwrap()
    });
    let t2 = thread::spawn(move || {
        let mut sc = Scheduler::new(Client::connect(&conn2, NoTls).unwrap(), 5_000, 3).unwrap();
        b2.wait();
        sc.acquire(&c2, acq_req(&w2, &s2, 1)).unwrap()
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    let won = [r1, r2]
        .into_iter()
        .filter(|r| matches!(r.outcome, Some(proto::acquire_response::Outcome::Task(_))))
        .count();
    assert_eq!(won, 1, "exactly one racing worker must win the lease");

    // Capacity enforcement across two connections for the SAME worker with capacity=1
    // even when 2 queued jobs exist.
    let job_a = unique("job-cap-a");
    let job_b = unique("job-cap-b");
    setup.submit(&job_a, "rev-1", 0, &sample_problem(4)).unwrap();
    setup.submit(&job_b, "rev-1", 0, &sample_problem(4)).unwrap();

    let wc = unique("w-cap");
    let cc = peer_fp("cap-cert");
    let sc_id = setup
        .register(&cc, reg_req(&wc, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    let cap_barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let conn_i = conn.clone();
        let cc_i = cc.clone();
        let wc_i = wc.clone();
        let sid_i = sc_id.clone();
        let bar = cap_barrier.clone();
        handles.push(thread::spawn(move || {
            let mut sc = Scheduler::new(Client::connect(&conn_i, NoTls).unwrap(), 5_000, 3).unwrap();
            bar.wait();
            sc.acquire(&cc_i, acq_req(&wc_i, &sid_i, 1)).unwrap()
        }));
    }
    let cap_wins = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|r| matches!(r.outcome, Some(proto::acquire_response::Outcome::Task(_))))
        .count();
    assert_eq!(cap_wins, 1, "capacity=1 must not issue 2 concurrent leases");
}

#[test]
fn reconnect_preserves_leases_and_stale_generation_is_cancelled() {
    reset_scheduler_tables();
    let Some(mut sched1) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-reconnect");
    let problem = sample_problem(6);
    sched1.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-rec");
    let cert = peer_fp("cert-rec");
    let sid = sched1
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched1.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();
    drop(sched1);

    // Reconnect a brand new Scheduler instance over a fresh DB connection.
    let mut sched2 = make_scheduler(30_000, 3).unwrap();
    let hb = sched2
        .heartbeat(&cert, hb_req(&w, &sid, vec![(lease.clone(), 42, 7)]))
        .expect("heartbeat after reconnect");
    assert_eq!(hb.directives.len(), 1);
    assert!(!hb.directives[0].cancel);

    // Stale generation gets cancel=true and cannot fetch chunks.
    let mut stale = lease.clone();
    stale.generation = lease.generation + 1;
    let stale_hb = sched2
        .heartbeat(&cert, hb_req(&w, &sid, vec![(stale.clone(), 100, 10)]))
        .expect("stale heartbeat");
    assert!(stale_hb.directives[0].cancel);
    assert!(sched2
        .fetch(
            &cert,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(stale),
                sha256_hex: task.input.as_ref().unwrap().sha256_hex.clone(),
                offset: 0,
                max_bytes: 1024,
            },
        )
        .is_err());

    // Verify counters were updated monotonically on the valid lease.
    let mut db = raw_client().unwrap();
    let (nodes, pruned): (i64, i64) = db
        .query_one(
            "SELECT nodes, pruned FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&lease.task_id],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    assert_eq!((nodes, pruned), (42, 7));
}

#[test]
fn expiry_backoff_checkpoint_preservation_and_retry_exhaustion() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 2) else {
        return;
    };
    let job_id = unique("job-expiry");
    let problem = sample_problem(6);
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    // Advance a custom checkpoint and store it in DB to verify reap preserves it.
    let mut engine = Engine::new(&problem).unwrap();
    engine.advance(3).unwrap();
    let (custom_cp, custom_cp_digest) = compute_rpc::encode_checkpoint(&engine).unwrap();

    let w = unique("w-exp");
    let cert = peer_fp("cert-exp");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    let task1 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease1 = task1.lease.unwrap();
    assert_eq!(lease1.generation, 1);

    // Simulate expired lease and stored checkpoint via SQL clock adjustment.
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET checkpoint = $1, checkpoint_digest = $2,
             nodes = 15, pruned = 3,
             lease_expires_at = now() - interval '2 seconds'
         WHERE task_id = $3",
        &[&custom_cp, &custom_cp_digest, &lease1.task_id],
    )
    .unwrap();

    // Expired lease cannot renew or fetch even before reap runs.
    let hb_exp = sched
        .heartbeat(&cert, hb_req(&w, &sid, vec![(lease1.clone(), 99, 9)]))
        .unwrap();
    assert!(hb_exp.directives[0].cancel);
    assert!(sched
        .fetch(
            &cert,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease1.clone()),
                sha256_hex: task1.input.as_ref().unwrap().sha256_hex.clone(),
                offset: 0,
                max_bytes: 1024,
            },
        )
        .is_err());

    // Reap requeues task with backoff and preserves checkpoint.
    assert_eq!(sched.reap().unwrap(), 1);
    let backoff_set: bool = db
        .query_one(
            "SELECT available_at > now() FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&lease1.task_id],
        )
        .unwrap()
        .get(0);
    assert!(backoff_set, "requeued task must have future available_at backoff");

    // Not immediately acquirable during backoff.
    assert!(unwrap_idle(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap()) > 0);

    // Advance clock past backoff via SQL adjustment.
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = now() - interval '1 second'
         WHERE task_id = $1",
        &[&lease1.task_id],
    )
    .unwrap();

    let task2 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease2 = task2.lease.unwrap();
    assert_eq!(lease2.generation, 2);
    assert_eq!(task2.checkpoint.as_deref(), Some(custom_cp.as_slice()));

    // Old generation still cancelled.
    let old_hb = sched
        .heartbeat(&cert, hb_req(&w, &sid, vec![(lease1, 100, 10)]))
        .unwrap();
    assert!(old_hb.directives[0].cancel);

    // Expire second (final) attempt -> job transitions to failed, NEVER done.
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET lease_expires_at = now() - interval '2 seconds'
         WHERE task_id = $1",
        &[&lease2.task_id],
    )
    .unwrap();
    assert_eq!(sched.reap().unwrap(), 1);

    let (job_status, task_status): (String, String) = db
        .query_one(
            "SELECT j.status, t.status
             FROM foxy_scout.scheduler_job j
             JOIN foxy_scout.scheduler_task t ON t.job_id = j.job_id
             WHERE j.job_id = $1",
            &[&job_id],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    assert_eq!(job_status, "failed");
    assert_eq!(task_status, "failed");
    assert!(unwrap_idle(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap()) > 0);
}

#[test]
fn priority_aging_and_fifo_ordering() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let problem = sample_problem(4);

    sched.submit("job-fifo-1", "rev-1", 5, &problem).unwrap();
    sched.submit("job-fifo-2", "rev-1", 5, &problem).unwrap();
    sched.submit("job-high", "rev-1", 10, &problem).unwrap();
    sched.submit("job-aged-low", "rev-1", 0, &problem).unwrap();

    // Age job-aged-low by 20 minutes (+20 effective priority, beating 10).
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = now() - interval '20 minutes'
         WHERE job_id = 'job-aged-low'",
        &[],
    )
    .unwrap();

    let w = unique("w-prio");
    let cert = peer_fp("cert-prio");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 4))
        .unwrap()
        .session_id;

    let mut order = Vec::new();
    for _ in 0..4 {
        let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 4)).unwrap());
        order.push(task.lease.unwrap().job_id);
    }
    assert_eq!(
        order,
        vec!["job-aged-low", "job-high", "job-fifo-1", "job-fifo-2"]
    );
}

#[test]
fn cancellation_blocks_heartbeat_and_fetch_and_is_idempotent() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let job_id = unique("job-cancel");
    sched.submit(&job_id, "rev-1", 0, &sample_problem(5)).unwrap();

    let w = unique("w-cancel");
    let cert = peer_fp("cert-cancel");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();

    sched.cancel(&job_id).expect("cancel running job");
    sched.cancel(&job_id).expect("repeated cancel is idempotent");

    let hb = sched
        .heartbeat(&cert, hb_req(&w, &sid, vec![(lease.clone(), 5, 1)]))
        .unwrap();
    assert!(hb.directives[0].cancel);
    assert!(sched
        .fetch(
            &cert,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease),
                sha256_hex: task.input.as_ref().unwrap().sha256_hex.clone(),
                offset: 0,
                max_bytes: 1024,
            },
        )
        .is_err());
    assert!(unwrap_idle(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap()) > 0);
}

#[test]
fn idle_compatible_worker_requests_bounded_split_directives() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-split");
    sched.submit(&job_id, "rev-1", 0, &sample_problem(6)).unwrap();

    let w_busy = unique("w-busy");
    let c_busy = peer_fp("cert-busy");
    let s_busy = sched
        .register(&c_busy, reg_req(&w_busy, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&c_busy, acq_req(&w_busy, &s_busy, 1)).unwrap());
    let lease = task.lease.unwrap();

    // Non-compatible search-only idle worker must NOT trigger split demand.
    let w_search = unique("w-search-idle");
    let c_search = peer_fp("cert-search-idle");
    let s_search = sched
        .register(&c_search, reg_req(&w_search, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;
    unwrap_idle(sched.acquire(&c_search, acq_req(&w_search, &s_search, 1)).unwrap());
    let hb0 = sched
        .heartbeat(&c_busy, hb_req(&w_busy, &s_busy, vec![(lease.clone(), 1, 0)]))
        .unwrap();
    assert!(!hb0.directives[0].split);

    // Compatible idle worker triggers split demand, bounded to MAX_SPLIT_REQUESTS_PER_TASK.
    let w_idle = unique("w-idle");
    let c_idle = peer_fp("cert-idle");
    let s_idle = sched
        .register(&c_idle, reg_req(&w_idle, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    let mut db = raw_client().unwrap();
    let mut observed_splits = 0;
    for attempt in 0..(MAX_SPLIT_REQUESTS_PER_TASK + 2) {
        if attempt > 0 {
            // Advance past split cooldown via controlled SQL adjustment.
            db.execute(
                "UPDATE foxy_scout.scheduler_task
                 SET split_requested_at = now() - interval '60 seconds'
                 WHERE task_id = $1",
                &[&lease.task_id],
            )
            .unwrap();
        }
        unwrap_idle(sched.acquire(&c_idle, acq_req(&w_idle, &s_idle, 1)).unwrap());
        let hb = sched
            .heartbeat(&c_busy, hb_req(&w_busy, &s_busy, vec![(lease.clone(), (attempt + 2) as u64, 0)]))
            .unwrap();
        if hb.directives[0].split {
            observed_splits += 1;
            // Second heartbeat without a new demand must not repeat split=true.
            let hb_repeat = sched
                .heartbeat(&c_busy, hb_req(&w_busy, &s_busy, vec![(lease.clone(), (attempt + 2) as u64, 0)]))
                .unwrap();
            assert!(!hb_repeat.directives[0].split);
        }
    }
    assert_eq!(observed_splits, MAX_SPLIT_REQUESTS_PER_TASK);
}

#[test]
fn chunk_fetch_reconstructs_problem_and_rejects_bad_digest_or_offset() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-chunks");
    // Build a problem whose encoded JSON exceeds a small chunk size so multiple
    // SQL substring fetches are exercised.
    let problem = sample_problem(80);
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-chunk");
    let cert = peer_fp("cert-chunk");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();
    let input = task.input.unwrap();
    assert!(input.length_bytes > 2048, "expected multi-chunk payload");

    let chunk_size: u32 = 1024;
    assert!((chunk_size as usize) <= MAX_CHUNK_BYTES);
    let mut assembler = ChunkAssembler::new(&input).unwrap();
    let mut offset = 0u64;
    let mut chunks = 0u32;
    loop {
        let req = proto::FetchChunkRequest {
            protocol_version: PROTOCOL_VERSION,
            lease: Some(lease.clone()),
            sha256_hex: input.sha256_hex.clone(),
            offset,
            max_bytes: chunk_size,
        };
        let resp = sched.fetch(&cert, req.clone()).expect("fetch chunk");
        compute_rpc::validate_fetch_chunk_response(&resp, &req).expect("valid chunk response");
        offset += resp.data.len() as u64;
        chunks += 1;
        if assembler.push(&resp).expect("assemble chunk") {
            break;
        }
    }
    assert!(chunks > 1);
    let bytes = assembler.finish().expect("finish assembly");
    let decoded = compute_rpc::decode_problem(&bytes, &input.sha256_hex).expect("decode problem");
    assert_eq!(decoded, problem);

    // Wrong digest rejected.
    assert!(sched
        .fetch(
            &cert,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease.clone()),
                sha256_hex: peer_fp("wrong-digest"),
                offset: 0,
                max_bytes: chunk_size,
            },
        )
        .is_err());

    // Offset at/beyond EOF rejected.
    assert!(sched
        .fetch(
            &cert,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease),
                sha256_hex: input.sha256_hex,
                offset: input.length_bytes,
                max_bytes: chunk_size,
            },
        )
        .is_err());
}

fn make_report(
    lease: &proto::Lease,
    seq: u64,
    kind: proto::ReportKind,
    nodes: u64,
    pruned: u64,
    upper_bound: Option<i64>,
    incumbent: Option<Vec<u8>>,
    checkpoint: Option<Vec<u8>>,
    sibling_frontier: Option<Vec<u8>>,
    error: Option<proto::ErrorDetail>,
) -> proto::ReportRequest {
    proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease.clone()),
        report_seq: seq,
        kind: kind as i32,
        counters: Some(proto::Counters { nodes, pruned }),
        upper_bound,
        incumbent,
        checkpoint,
        sibling_frontier,
        search_result: None,
        error,
    }
}

fn cp_report(lease: &proto::Lease, seq: u64, engine: &Engine, inc: Option<Vec<u8>>) -> proto::ReportRequest {
    let progress = engine.progress().unwrap();
    let (cp, _) = compute_rpc::encode_checkpoint(engine).unwrap();
    make_report(
        lease,
        seq,
        proto::ReportKind::Checkpoint,
        progress.nodes,
        progress.pruned,
        progress.upper_bound,
        inc,
        Some(cp),
        None,
        None,
    )
}

fn complete_report(lease: &proto::Lease, seq: u64, engine: &Engine, include_incumbent: bool) -> proto::ReportRequest {
    let progress = engine.progress().unwrap();
    let (cp, _) = compute_rpc::encode_checkpoint(engine).unwrap();
    let inc = if include_incumbent {
        progress
            .best
            .as_ref()
            .map(|b| compute_rpc::encode_solution(b).unwrap().0)
    } else {
        None
    };
    make_report(
        lease,
        seq,
        proto::ReportKind::Complete,
        progress.nodes,
        progress.pruned,
        progress.upper_bound,
        inc,
        Some(cp),
        None,
        None,
    )
}

fn splittable_problem() -> Problem {
    let mut candidates = Vec::new();
    for i in 1..=10 {
        candidates.push(Candidate {
            id: i as u64,
            fee_cents: Some(1_000_000 + (i as u64) * 50_000),
            weekly_cents: Some(10_000 + (i as u64) * 1_000),
            club_trained: Some(i % 2 == 0),
            association_trained: Some(i % 3 != 0),
            scores: vec![
                Some(50 + ((i * 7) as i32 % 40)),
                Some(55 + ((i * 11) as i32 % 35)),
                Some(45 + ((i * 13) as i32 % 45)),
            ],
        });
    }
    Problem {
        slots: 3,
        candidates,
        fee_cap: 10_000_000,
        weekly_cap: 100_000,
        min_club: 1,
        min_association: 2,
    }
}

fn solve_to_done(engine: &mut Engine) {
    loop {
        let p = engine.advance(16).unwrap();
        if p.complete {
            break;
        }
    }
}

fn advance_until_splittable(engine: &mut Engine) -> (Vec<u8>, Vec<u8>) {
    for _ in 0..32 {
        let p = engine.advance(1).unwrap();
        assert!(!p.complete, "problem exhausted before splitting");
        if let Some(sibling) = engine.split().unwrap() {
            let (retained, _) = compute_rpc::encode_checkpoint(engine).unwrap();
            return (retained, sibling);
        }
    }
    panic!("could not find a splittable frontier");
}

#[test]
fn checkpoint_retry_after_heartbeat_ahead_and_regression_rejection() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-hb-ahead");
    let problem = splittable_problem();
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-hb-ahead");
    let cert = peer_fp("cert-hb-ahead");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();

    let mut engine = Engine::restore(&problem, task.checkpoint.as_deref().unwrap()).unwrap();
    engine.advance(2).unwrap();
    let p1 = engine.progress().unwrap();
    let req1 = cp_report(&lease, 1, &engine, None);
    let ack1 = sched.report(&cert, req1.clone()).expect("accept checkpoint 1");
    assert_eq!(ack1.accepted_seq, 1);
    assert!(!ack1.cancel);

    // Heartbeat races far ahead of durable checkpoint counters.
    let hb = sched
        .heartbeat(&cert, hb_req(&w, &sid, vec![(lease.clone(), 10_000, 5_000)]))
        .unwrap();
    assert!(!hb.directives[0].cancel);

    // Exact retry of seq=1 returns identical ack without mutation.
    let retry1 = sched.report(&cert, req1.clone()).expect("retry checkpoint 1");
    assert_eq!(retry1, ack1);

    // Summary reflects durable checkpoint counters, not inflated heartbeat estimates.
    let sum = sched.summary(&job_id).unwrap();
    assert_eq!(sum.status, "running");
    assert_eq!((sum.nodes, sum.pruned), (p1.nodes, p1.pruned));
    assert_eq!(sum.upper_bound, p1.upper_bound);

    // Advancing past durable checkpoint (still far below heartbeat estimate) succeeds.
    let earlier_engine = engine.clone();
    engine.advance(3).unwrap();
    let p2 = engine.progress().unwrap();
    assert!(p2.nodes < 10_000);
    let ack2 = sched
        .report(&cert, cp_report(&lease, 2, &engine, None))
        .expect("checkpoint 2 must not be invalidated by heartbeat ahead");
    assert_eq!(ack2.accepted_seq, 2);

    // Regression below last durable checkpoint is rejected.
    assert!(sched
        .report(&cert, cp_report(&lease, 3, &earlier_engine, None))
        .is_err());

    // After expiry and reassignment, resuming from durable checkpoint succeeds.
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET lease_expires_at = now() - interval '2 seconds'
         WHERE task_id = $1",
        &[&lease.task_id],
    )
    .unwrap();
    assert_eq!(sched.reap().unwrap(), 1);
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = now() - interval '1 second'
         WHERE task_id = $1",
        &[&lease.task_id],
    )
    .unwrap();

    let task2 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease2 = task2.lease.unwrap();
    assert_eq!(lease2.generation, 2);
    let mut resumed = Engine::restore(&problem, task2.checkpoint.as_deref().unwrap()).unwrap();
    resumed.advance(1).unwrap();
    let ack_resumed = sched
        .report(&cert, cp_report(&lease2, 1, &resumed, None))
        .expect("resumed checkpoint after heartbeat ahead must succeed");
    assert_eq!(ack_resumed.accepted_seq, 1);
}

#[test]
fn expiry_reassignment_resets_report_seq_and_rejects_gaps_and_changed_replay() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-seq");
    let problem = splittable_problem();
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-seq");
    let cert = peer_fp("cert-seq");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task1 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease1 = task1.lease.unwrap();
    let mut engine = Engine::restore(&problem, task1.checkpoint.as_deref().unwrap()).unwrap();

    // First report must be seq=1, not seq=2.
    engine.advance(1).unwrap();
    assert!(sched.report(&cert, cp_report(&lease1, 2, &engine, None)).is_err());

    let req1 = cp_report(&lease1, 1, &engine, None);
    let ack1 = sched.report(&cert, req1.clone()).expect("seq 1 accepted");
    assert_eq!(ack1.accepted_seq, 1);

    // Gap (seq=3) rejected.
    engine.advance(1).unwrap();
    assert!(sched.report(&cert, cp_report(&lease1, 3, &engine, None)).is_err());

    // Changed replay at seq=1 rejected.
    let mut changed = req1.clone();
    changed.upper_bound = changed.upper_bound.map(|b| b.saturating_add(1));
    assert!(sched.report(&cert, changed).is_err());

    // Expire and reassign -> seq restarts at 1 for generation 2.
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET lease_expires_at = now() - interval '2 seconds'
         WHERE task_id = $1",
        &[&lease1.task_id],
    )
    .unwrap();
    assert_eq!(sched.reap().unwrap(), 1);
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = now() - interval '1 second'
         WHERE task_id = $1",
        &[&lease1.task_id],
    )
    .unwrap();

    let task2 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease2 = task2.lease.unwrap();
    assert_eq!(lease2.generation, 2);

    // Stale generation 1 rejected (both retry and next).
    assert!(sched.report(&cert, req1).is_err());
    assert!(sched.report(&cert, cp_report(&lease1, 2, &engine, None)).is_err());

    // Generation 2 must start at seq=1, not seq=2.
    assert!(sched.report(&cert, cp_report(&lease2, 2, &engine, None)).is_err());
    let ack2 = sched
        .report(&cert, cp_report(&lease2, 1, &engine, None))
        .expect("generation 2 seq=1 accepted");
    assert_eq!(ack2.accepted_seq, 1);
}

#[test]
fn invalid_best_rejected_and_tied_improvement_keeps_lowest_lex_ids() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-best");
    // Construct a problem with two equal-score optimal assignments:
    // [1, 2] and [3, 4] both score 100, and [1, 2] < [3, 4] lexicographically.
    let problem = Problem {
        slots: 2,
        candidates: vec![
            Candidate {
                id: 1,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(50), Some(10)],
            },
            Candidate {
                id: 2,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(10), Some(50)],
            },
            Candidate {
                id: 3,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(50), Some(10)],
            },
            Candidate {
                id: 4,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(10), Some(50)],
            },
            Candidate {
                id: 5,
                fee_cents: Some(500), // exceeds fee_cap when paired with 1
                weekly_cents: Some(10),
                club_trained: Some(false),
                association_trained: Some(false),
                scores: vec![Some(99), Some(99)],
            },
        ],
        fee_cap: 300,
        weekly_cap: 50,
        min_club: 0,
        min_association: 0,
    };
    // Clear initial greedy incumbent so we exercise Improve transitions from a clean slate.
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_job
         SET incumbent = NULL, incumbent_digest = NULL, incumbent_score = NULL
         WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();

    let w = unique("w-best");
    let cert = peer_fp("cert-best");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();

    let sol_worse = optimizer::evaluate(&problem, &[2, 1]).unwrap(); // score 20
    let sol_high_lex = optimizer::evaluate(&problem, &[3, 4]).unwrap(); // score 100
    let sol_low_lex = optimizer::evaluate(&problem, &[1, 2]).unwrap(); // score 100

    // Forged score rejected.
    let mut forged_score = sol_low_lex.clone();
    forged_score.score += 500;
    let (forged_bytes, _) = compute_rpc::encode_solution(&forged_score).unwrap();
    assert!(sched
        .report(
            &cert,
            make_report(
                &lease,
                1,
                proto::ReportKind::Improve,
                0,
                0,
                None,
                Some(forged_bytes),
                None,
                None,
                None,
            ),
        )
        .is_err());

    // Infeasible assignment (exceeds fee cap) rejected.
    let infeasible = Solution {
        ids: vec![5, 1],
        score: 109,
        fee_cents: 600,
        weekly_cents: 20,
        club_count: 1,
        association_count: 1,
    };
    let (infeas_bytes, _) = compute_rpc::encode_solution(&infeasible).unwrap();
    assert!(sched
        .report(
            &cert,
            make_report(
                &lease,
                1,
                proto::ReportKind::Improve,
                0,
                0,
                None,
                Some(infeas_bytes),
                None,
                None,
                None,
            ),
        )
        .is_err());

    // Duplicate ID rejected.
    let dup = Solution {
        ids: vec![1, 1],
        score: 60,
        fee_cents: 200,
        weekly_cents: 20,
        club_count: 2,
        association_count: 2,
    };
    let (dup_bytes, _) = compute_rpc::encode_solution(&dup).unwrap();
    assert!(sched
        .report(
            &cert,
            make_report(
                &lease,
                1,
                proto::ReportKind::Improve,
                0,
                0,
                None,
                Some(dup_bytes),
                None,
                None,
                None,
            ),
        )
        .is_err());

    // Valid [3, 4] (score 100) accepted and published via heartbeat.
    let (high_bytes, _) = compute_rpc::encode_solution(&sol_high_lex).unwrap();
    sched
        .report(
            &cert,
            make_report(
                &lease,
                1,
                proto::ReportKind::Improve,
                0,
                0,
                None,
                Some(high_bytes),
                None,
                None,
                None,
            ),
        )
        .expect("accept [3, 4]");
    assert_eq!(sched.summary(&job_id).unwrap().best, Some(sol_high_lex.clone()));

    // Worse solution [2, 1] (score 20) accepted without replacing incumbent.
    let (worse_bytes, _) = compute_rpc::encode_solution(&sol_worse).unwrap();
    sched
        .report(
            &cert,
            make_report(
                &lease,
                2,
                proto::ReportKind::Improve,
                0,
                0,
                None,
                Some(worse_bytes),
                None,
                None,
                None,
            ),
        )
        .expect("accept worse without overwriting");
    assert_eq!(sched.summary(&job_id).unwrap().best, Some(sol_high_lex));

    // Tied score [1, 2] (score 100, lower lex IDs) replaces [3, 4] and publishes on heartbeat.
    let (low_bytes, _) = compute_rpc::encode_solution(&sol_low_lex).unwrap();
    sched
        .report(
            &cert,
            make_report(
                &lease,
                3,
                proto::ReportKind::Improve,
                0,
                0,
                None,
                Some(low_bytes.clone()),
                None,
                None,
                None,
            ),
        )
        .expect("accept tied lower-lex improvement");
    assert_eq!(sched.summary(&job_id).unwrap().best, Some(sol_low_lex));

    let hb = sched
        .heartbeat(&cert, hb_req(&w, &sid, vec![(lease, 1, 0)]))
        .unwrap();
    assert_eq!(hb.directives[0].incumbent.as_deref(), Some(low_bytes.as_slice()));
}

#[test]
fn split_retry_is_idempotent_and_forged_sibling_rolls_back() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-split-tx");
    let problem = splittable_problem();
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-split-tx");
    let cert = peer_fp("cert-split-tx");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();

    let mut engine = Engine::restore(&problem, task.checkpoint.as_deref().unwrap()).unwrap();
    let mut split_engine = engine.clone();
    let (retained_unacked, sibling_unacked) = advance_until_splittable(&mut split_engine);
    let sp_prog = split_engine.progress().unwrap();

    // Split against unacknowledged state (before base checkpoint) must be rejected.
    assert!(sched
        .report(
            &cert,
            make_report(
                &lease,
                1,
                proto::ReportKind::Split,
                sp_prog.nodes,
                sp_prog.pruned,
                sp_prog.upper_bound,
                None,
                Some(retained_unacked),
                Some(sibling_unacked),
                None,
            ),
        )
        .is_err());

    // Advance and acknowledge base checkpoint at seq=1.
    loop {
        let p = engine.advance(1).unwrap();
        assert!(!p.complete);
        let mut probe = engine.clone();
        if probe.split().unwrap().is_some() {
            break;
        }
    }
    let ack1 = sched
        .report(&cert, cp_report(&lease, 1, &engine, None))
        .expect("acknowledge splittable base checkpoint");
    assert_eq!(ack1.accepted_seq, 1);

    let mut ret_engine = engine.clone();
    let sibling_bytes = ret_engine.split().unwrap().expect("must split");
    let (retained_bytes, _) = compute_rpc::encode_checkpoint(&ret_engine).unwrap();
    let ret_prog = ret_engine.progress().unwrap();

    // Forged sibling (passing unsplit base checkpoint as sibling) rolls back atomically.
    let (base_bytes, _) = compute_rpc::encode_checkpoint(&engine).unwrap();
    assert!(sched
        .report(
            &cert,
            make_report(
                &lease,
                2,
                proto::ReportKind::Split,
                ret_prog.nodes,
                ret_prog.pruned,
                ret_prog.upper_bound,
                None,
                Some(retained_bytes.clone()),
                Some(base_bytes),
                None,
            ),
        )
        .is_err());

    let mut db = raw_client().unwrap();
    let task_count_after_reject: i64 = db
        .query_one(
            "SELECT count(*) FROM foxy_scout.scheduler_task WHERE job_id = $1",
            &[&job_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(task_count_after_reject, 1);

    // Real split succeeds atomically at seq=2.
    let split_req = make_report(
        &lease,
        2,
        proto::ReportKind::Split,
        ret_prog.nodes,
        ret_prog.pruned,
        ret_prog.upper_bound,
        None,
        Some(retained_bytes),
        Some(sibling_bytes.clone()),
        None,
    );
    let ack2 = sched.report(&cert, split_req.clone()).expect("accept valid split");
    assert_eq!(ack2.accepted_seq, 2);

    // Exact retry of split returns same ack without creating another sibling.
    let retry2 = sched.report(&cert, split_req).expect("retry exact split");
    assert_eq!(retry2, ack2);

    let rows = db
        .query(
            "SELECT task_id, status, nodes, pruned, checkpoint_nodes, checkpoint_pruned
             FROM foxy_scout.scheduler_task
             WHERE job_id = $1
             ORDER BY created_at ASC, seq ASC",
            &[&job_id],
        )
        .unwrap();
    assert_eq!(rows.len(), 2, "retry must not insert a duplicate sibling");
    assert_eq!(rows[0].get::<_, String>(1), "leased");
    assert_eq!(rows[1].get::<_, String>(1), "queued");
    assert_eq!(rows[1].get::<_, i64>(2), 0);
    assert_eq!(rows[1].get::<_, i64>(3), 0);
    assert_eq!(rows[1].get::<_, i64>(4), 0);
    assert_eq!(rows[1].get::<_, i64>(5), 0);
}

#[test]
fn racing_final_completions_and_end_to_end_split_vs_serial() {
    reset_scheduler_tables();
    let Some(conn) = connection_string() else {
        return;
    };
    let mut sched = Scheduler::new(Client::connect(&conn, NoTls).unwrap(), 30_000, 3).unwrap();
    let job_id = unique("job-e2e-split");
    let problem = splittable_problem();
    let serial = optimizer::solve(&problem).expect("serial solve");
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w1 = unique("w-race-fin-1");
    let c1 = peer_fp("cert-race-fin-1");
    let s1 = sched
        .register(&c1, reg_req(&w1, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let w2 = unique("w-race-fin-2");
    let c2 = peer_fp("cert-race-fin-2");
    let s2 = sched
        .register(&c2, reg_req(&w2, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    let t1 = unwrap_task(sched.acquire(&c1, acq_req(&w1, &s1, 1)).unwrap());
    let lease1 = t1.lease.unwrap();
    let mut e1 = Engine::restore(&problem, t1.checkpoint.as_deref().unwrap()).unwrap();
    loop {
        let p = e1.advance(1).unwrap();
        assert!(!p.complete);
        let mut probe = e1.clone();
        if probe.split().unwrap().is_some() {
            break;
        }
    }
    sched.report(&c1, cp_report(&lease1, 1, &e1, None)).unwrap();

    let sibling_bytes = e1.split().unwrap().expect("split frontier");
    let (ret_bytes, _) = compute_rpc::encode_checkpoint(&e1).unwrap();
    let rp = e1.progress().unwrap();
    sched
        .report(
            &c1,
            make_report(
                &lease1,
                2,
                proto::ReportKind::Split,
                rp.nodes,
                rp.pruned,
                rp.upper_bound,
                None,
                Some(ret_bytes),
                Some(sibling_bytes),
                None,
            ),
        )
        .unwrap();

    let t2 = unwrap_task(sched.acquire(&c2, acq_req(&w2, &s2, 1)).unwrap());
    let lease2 = t2.lease.unwrap();
    let mut e2 = Engine::restore(&problem, t2.checkpoint.as_deref().unwrap()).unwrap();

    // Unknown upper_bound on any open task yields summary.upper_bound == None.
    let mut db = raw_client().unwrap();
    let saved_ub: Option<i64> = db
        .query_one(
            "SELECT upper_bound FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&lease2.task_id],
        )
        .unwrap()
        .get(0);
    db.execute(
        "UPDATE foxy_scout.scheduler_task SET upper_bound = NULL WHERE task_id = $1",
        &[&lease2.task_id],
    )
    .unwrap();
    assert_eq!(sched.summary(&job_id).unwrap().upper_bound, None);
    db.execute(
        "UPDATE foxy_scout.scheduler_task SET upper_bound = $1 WHERE task_id = $2",
        &[&saved_ub, &lease2.task_id],
    )
    .unwrap();
    assert!(sched.summary(&job_id).unwrap().upper_bound.is_some());

    // Solve both siblings to exhaustion outside DB locks.
    solve_to_done(&mut e1);
    solve_to_done(&mut e2);
    // Omit incumbent on e1 COMPLETE to verify reconciliation from restored checkpoint.
    let comp1 = complete_report(&lease1, 3, &e1, false);
    let comp2 = complete_report(&lease2, 1, &e2, true);

    // Race final completions concurrently across two DB connections.
    let barrier = Arc::new(Barrier::new(2));
    let conn1 = conn.clone();
    let conn2 = conn.clone();
    let c1_th = c1.clone();
    let c2_th = c2.clone();
    let b1 = barrier.clone();
    let b2 = barrier;
    let comp1_th = comp1.clone();
    let comp2_th = comp2.clone();

    let h1 = thread::spawn(move || {
        let mut sc = Scheduler::new(Client::connect(&conn1, NoTls).unwrap(), 30_000, 3).unwrap();
        b1.wait();
        sc.report(&c1_th, comp1_th)
    });
    let h2 = thread::spawn(move || {
        let mut sc = Scheduler::new(Client::connect(&conn2, NoTls).unwrap(), 30_000, 3).unwrap();
        b2.wait();
        sc.report(&c2_th, comp2_th)
    });

    let r1 = h1.join().unwrap().expect("worker 1 complete");
    let r2 = h2.join().unwrap().expect("worker 2 complete");
    assert_eq!(r1.accepted_seq, 3);
    assert_eq!(r2.accepted_seq, 1);

    // Exact last retry of COMPLETE returns same ack without mutation.
    assert_eq!(sched.report(&c1, comp1).unwrap(), r1);
    assert_eq!(sched.report(&c2, comp2).unwrap(), r2);

    let summary = sched.summary(&job_id).unwrap();
    assert_eq!(summary.status, "optimal");
    assert_eq!(summary.best, serial.best);
    assert_eq!(summary.upper_bound, serial.best.as_ref().map(|s| s.score));
    assert_eq!(summary.queued, 0);
    assert_eq!(summary.leased, 0);
    assert_eq!(summary.done, 2);
    assert_eq!(
        summary.nodes,
        e1.progress().unwrap().nodes + e2.progress().unwrap().nodes
    );
    assert_eq!(
        summary.pruned,
        e1.progress().unwrap().pruned + e2.progress().unwrap().pruned
    );
}

#[test]
fn failure_report_preserves_checkpoint_backs_off_and_exhausts_without_done() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 2) else {
        return;
    };
    let job_id = unique("job-fail-rep");
    let problem = splittable_problem();
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-fail-rep");
    let cert = peer_fp("cert-fail-rep");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let t1 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease1 = t1.lease.unwrap();

    let mut engine = Engine::restore(&problem, t1.checkpoint.as_deref().unwrap()).unwrap();
    engine.advance(3).unwrap();
    let (saved_cp, _) = compute_rpc::encode_checkpoint(&engine).unwrap();
    let saved_prog = engine.progress().unwrap();
    sched.report(&cert, cp_report(&lease1, 1, &engine, None)).unwrap();

    // First failure (attempt 1 of 2): requeues with backoff and preserves checkpoint.
    let fail1 = make_report(
        &lease1,
        2,
        proto::ReportKind::Failure,
        0,
        0,
        None,
        None,
        None,
        None,
        Some(proto::ErrorDetail {
            code: "solver_error".to_string(),
            message: "transient failure".to_string(),
        }),
    );
    let ack1 = sched.report(&cert, fail1.clone()).expect("accept failure 1");
    assert_eq!(ack1.accepted_seq, 2);
    // Exact retry before re-acquire returns same ack.
    assert_eq!(sched.report(&cert, fail1).unwrap(), ack1);

    let sum_retry = sched.summary(&job_id).unwrap();
    assert_eq!(sum_retry.status, "queued");
    assert_eq!(sum_retry.queued, 1);
    assert_eq!(sum_retry.upper_bound, saved_prog.upper_bound);

    let mut db = raw_client().unwrap();
    let (backoff_set, stored_cp): (bool, Vec<u8>) = db
        .query_one(
            "SELECT available_at > now(), checkpoint FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&lease1.task_id],
        )
        .map(|r| (r.get(0), r.get(1)))
        .unwrap();
    assert!(backoff_set);
    assert_eq!(stored_cp, saved_cp);

    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = now() - interval '1 second'
         WHERE task_id = $1",
        &[&lease1.task_id],
    )
    .unwrap();

    // Second failure (attempt 2 of 2): exhausts retries -> failed, never done.
    let t2 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease2 = t2.lease.unwrap();
    assert_eq!(lease2.generation, 2);
    assert_eq!(t2.checkpoint.as_deref(), Some(saved_cp.as_slice()));

    let fail2 = make_report(
        &lease2,
        1,
        proto::ReportKind::Failure,
        saved_prog.nodes,
        saved_prog.pruned,
        None,
        None,
        None,
        None,
        Some(proto::ErrorDetail {
            code: "solver_panic".to_string(),
            message: "fatal crash".to_string(),
        }),
    );
    let ack2 = sched.report(&cert, fail2.clone()).expect("accept final failure");
    assert_eq!(ack2.accepted_seq, 1);
    // Exact retry of final failure returns same ack.
    assert_eq!(sched.report(&cert, fail2).unwrap(), ack2);

    let sum_failed = sched.summary(&job_id).unwrap();
    assert_eq!(sum_failed.status, "failed");
    assert_eq!(sum_failed.upper_bound, None);

    // Completion after failure must be rejected.
    let mut done_engine = engine;
    solve_to_done(&mut done_engine);
    assert!(sched
        .report(&cert, complete_report(&lease2, 2, &done_engine, true))
        .is_err());
    assert_eq!(sched.summary(&job_id).unwrap().status, "failed");
}

#[test]
fn stale_cancelled_wrong_op_and_incomplete_reports_rejected_and_infeasible_summary() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-reject");
    let problem = splittable_problem();
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-reject");
    let cert = peer_fp("cert-reject");
    let other_cert = peer_fp("cert-other");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let t = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = t.lease.unwrap();
    let mut engine = Engine::restore(&problem, t.checkpoint.as_deref().unwrap()).unwrap();
    engine.advance(2).unwrap();

    // Wrong peer rejected.
    assert!(sched
        .report(&other_cert, cp_report(&lease, 1, &engine, None))
        .is_err());

    // Non-exhausted COMPLETE rejected.
    assert!(sched
        .report(&cert, complete_report(&lease, 1, &engine, true))
        .is_err());

    // COMPLETE without checkpoint rejected.
    assert!(sched
        .report(
            &cert,
            make_report(
                &lease,
                1,
                proto::ReportKind::Complete,
                engine.progress().unwrap().nodes,
                engine.progress().unwrap().pruned,
                engine.progress().unwrap().upper_bound,
                None,
                None,
                None,
                None,
            ),
        )
        .is_err());

    // Mismatched counters rejected.
    let mut bad_counters = cp_report(&lease, 1, &engine, None);
    bad_counters.counters = Some(proto::Counters { nodes: 999, pruned: 0 });
    assert!(sched.report(&cert, bad_counters).is_err());

    // Valid checkpoint accepted, then cancelled job rejects both retry and new report.
    let req1 = cp_report(&lease, 1, &engine, None);
    sched.report(&cert, req1.clone()).unwrap();
    sched.cancel(&job_id).unwrap();
    assert!(sched.report(&cert, req1).is_err());
    engine.advance(1).unwrap();
    assert!(sched.report(&cert, cp_report(&lease, 2, &engine, None)).is_err());
    let sum_cancelled = sched.summary(&job_id).unwrap();
    assert_eq!(sum_cancelled.status, "cancelled");
    assert_eq!(sum_cancelled.upper_bound, None);

    // Wrong operation rejected.
    let bad_op_job = unique("job-bad-op");
    sched.submit(&bad_op_job, "rev-1", 0, &problem).unwrap();
    let t_op = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease_op = t_op.lease.unwrap();
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_job SET operation = $1 WHERE job_id = $2",
        &[&(proto::Operation::Search as i32), &bad_op_job],
    )
    .unwrap();
    let e_op = Engine::restore(&problem, t_op.checkpoint.as_deref().unwrap()).unwrap();
    assert!(sched
        .report(&cert, cp_report(&lease_op, 1, &e_op, None))
        .is_err());
    sched.cancel(&bad_op_job).unwrap();

    // No early done when sibling remains open; infeasible job derives "infeasible".
    let inf_job = unique("job-infeasible");
    let infeasible_problem = Problem {
        slots: 2,
        candidates: vec![Candidate {
            id: 1,
            fee_cents: Some(1_000_000),
            weekly_cents: Some(10_000),
            club_trained: Some(false),
            association_trained: Some(false),
            scores: vec![Some(50), Some(50)],
        }],
        fee_cap: 100,
        weekly_cap: 100,
        min_club: 1,
        min_association: 1,
    };
    sched.submit(&inf_job, "rev-1", 0, &infeasible_problem).unwrap();
    assert_eq!(sched.summary(&inf_job).unwrap().status, "queued");
    let t_inf = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease_inf = t_inf.lease.unwrap();
    let mut e_inf = Engine::restore(&infeasible_problem, t_inf.checkpoint.as_deref().unwrap()).unwrap();
    solve_to_done(&mut e_inf);
    sched
        .report(&cert, complete_report(&lease_inf, 1, &e_inf, false))
        .expect("complete infeasible job");
    let inf_sum = sched.summary(&inf_job).unwrap();
    assert_eq!(inf_sum.status, "infeasible");
    assert_eq!(inf_sum.best, None);
    assert_eq!(inf_sum.upper_bound, None);
    assert_eq!(inf_sum.done, 1);
}

#[test]
fn no_early_done_while_split_sibling_is_open() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };
    let job_id = unique("job-no-early-done");
    let problem = splittable_problem();
    sched.submit(&job_id, "rev-1", 0, &problem).unwrap();

    let w = unique("w-no-early");
    let cert = peer_fp("cert-no-early");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let t1 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease1 = t1.lease.unwrap();
    let mut e1 = Engine::restore(&problem, t1.checkpoint.as_deref().unwrap()).unwrap();
    loop {
        let p = e1.advance(1).unwrap();
        assert!(!p.complete);
        let mut probe = e1.clone();
        if probe.split().unwrap().is_some() {
            break;
        }
    }
    sched.report(&cert, cp_report(&lease1, 1, &e1, None)).unwrap();
    let sibling_bytes = e1.split().unwrap().unwrap();
    let (ret_bytes, _) = compute_rpc::encode_checkpoint(&e1).unwrap();
    let rp = e1.progress().unwrap();
    sched
        .report(
            &cert,
            make_report(
                &lease1,
                2,
                proto::ReportKind::Split,
                rp.nodes,
                rp.pruned,
                rp.upper_bound,
                None,
                Some(ret_bytes),
                Some(sibling_bytes),
                None,
            ),
        )
        .unwrap();

    // Complete first task while sibling is still queued.
    solve_to_done(&mut e1);
    sched
        .report(&cert, complete_report(&lease1, 3, &e1, true))
        .unwrap();
    let mid = sched.summary(&job_id).unwrap();
    assert_eq!(mid.status, "running");
    assert_eq!(mid.done, 1);
    assert_eq!(mid.queued, 1);
    assert_eq!(mid.leased, 0);

    // Acquire and complete sibling -> transitions to optimal.
    let t2 = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease2 = t2.lease.unwrap();
    let mut e2 = Engine::restore(&problem, t2.checkpoint.as_deref().unwrap()).unwrap();
    solve_to_done(&mut e2);
    sched
        .report(&cert, complete_report(&lease2, 1, &e2, true))
        .unwrap();
    let fin = sched.summary(&job_id).unwrap();
    assert_eq!(fin.status, "optimal");
    assert_eq!(fin.done, 2);
    assert_eq!(fin.queued, 0);
    assert_eq!(fin.leased, 0);
}

fn wait_until_blocking_other_backend(observer: &mut Client, blocker_pid: i32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let blocking: bool = observer
            .query_one(
                "SELECT EXISTS (
                    SELECT 1
                    FROM pg_stat_activity
                    WHERE datname = current_database()
                      AND pid <> $1
                      AND state = 'active'
                      AND $1 = ANY(pg_blocking_pids(pid))
                 )",
                &[&blocker_pid],
            )
            .expect("query pg_stat_activity for blocked backend")
            .get(0);
        if blocking {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for second connection to block on task row lock"
        );
        thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn wait_until_lease_expired(blocker: &mut Client, task_id: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let expired: bool = blocker
            .query_one(
                "SELECT (lease_expires_at IS NOT NULL AND lease_expires_at <= clock_timestamp())
                 FROM foxy_scout.scheduler_task
                 WHERE task_id = $1",
                &[&task_id],
            )
            .expect("check lease expiry against clock_timestamp")
            .get(0);
        if expired {
            // Brief margin so clock_timestamp() is strictly past lease_expires_at.
            thread::sleep(std::time::Duration::from_millis(25));
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for task lease to expire"
        );
        thread::sleep(std::time::Duration::from_millis(15));
    }
}

#[test]
fn expired_blocked_heartbeat_and_report_after_lock_wait_make_no_update() {
    reset_scheduler_tables();
    let Some(conn) = connection_string() else {
        return;
    };
    let mut sched = Scheduler::new(Client::connect(&conn, NoTls).unwrap(), 5_000, 3).unwrap();
    let problem = splittable_problem();
    let w = unique("w-lock-exp");
    let cert = peer_fp("cert-lock-exp");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    // 1. Blocked heartbeat whose transaction starts BEFORE expiry must NOT renew
    //    or update counters once the row lock is released AFTER expiry.
    let hb_job = unique("job-hb-lock-exp");
    sched.submit(&hb_job, "rev-1", 0, &problem).unwrap();
    let hb_task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let hb_lease = hb_task.lease.unwrap();

    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET lease_expires_at = clock_timestamp() + interval '500 milliseconds'
         WHERE task_id = $1",
        &[&hb_lease.task_id],
    )
    .unwrap();
    let before_hb: (String, i64, i64, String) = db
        .query_one(
            "SELECT lease_expires_at::text, nodes, pruned, updated_at::text
             FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&hb_lease.task_id],
        )
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .unwrap();

    let mut blocker = Client::connect(&conn, NoTls).unwrap();
    let blocker_pid: i32 = blocker.query_one("SELECT pg_backend_pid()", &[]).unwrap().get(0);
    blocker.batch_execute("BEGIN").unwrap();
    blocker
        .query_one(
            "SELECT task_id FROM foxy_scout.scheduler_task WHERE task_id = $1 FOR UPDATE",
            &[&hb_lease.task_id],
        )
        .unwrap();

    let hb_conn = conn.clone();
    let hb_cert = cert.clone();
    let hb_w = w.clone();
    let hb_sid = sid.clone();
    let hb_lease_th = hb_lease.clone();
    let hb_handle = thread::spawn(move || {
        let mut sc = Scheduler::new(Client::connect(&hb_conn, NoTls).unwrap(), 5_000, 3).unwrap();
        sc.heartbeat(&hb_cert, hb_req(&hb_w, &hb_sid, vec![(hb_lease_th, 777, 88)]))
    });

    wait_until_blocking_other_backend(&mut db, blocker_pid);
    wait_until_lease_expired(&mut blocker, &hb_lease.task_id);
    blocker.batch_execute("ROLLBACK").unwrap();

    let hb_resp = hb_handle.join().unwrap().expect("heartbeat returns cancel directive");
    assert_eq!(hb_resp.directives.len(), 1);
    assert!(
        hb_resp.directives[0].cancel,
        "expired blocked heartbeat must return cancel=true after lock wait"
    );

    let after_hb: (String, i64, i64, String) = db
        .query_one(
            "SELECT lease_expires_at::text, nodes, pruned, updated_at::text
             FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&hb_lease.task_id],
        )
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .unwrap();
    assert_eq!(
        after_hb, before_hb,
        "expired blocked heartbeat must not mutate lease or counters"
    );

    // Reap the expired heartbeat job so the worker capacity is free.
    assert_eq!(sched.reap().unwrap(), 1);

    // 2. Blocked checkpoint report whose pre-read AND commit transaction start
    //    BEFORE expiry must reject after lock wait with zero DB mutation.
    let rep_job = unique("job-rep-lock-exp");
    sched.submit(&rep_job, "rev-1", 0, &problem).unwrap();
    let rep_task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let rep_lease = rep_task.lease.unwrap();

    let mut engine = Engine::restore(&problem, rep_task.checkpoint.as_deref().unwrap()).unwrap();
    engine.advance(2).unwrap();
    let rep_req = cp_report(&rep_lease, 1, &engine, None);

    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET lease_expires_at = clock_timestamp() + interval '500 milliseconds'
         WHERE task_id = $1",
        &[&rep_lease.task_id],
    )
    .unwrap();
    let before_rep: (Option<String>, i64, i64, i64, i64, i64, Option<String>, String, String) = db
        .query_one(
            "SELECT checkpoint_digest, checkpoint_nodes, checkpoint_pruned,
                    nodes, pruned, report_seq, last_report_digest,
                    lease_expires_at::text, updated_at::text
             FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&rep_lease.task_id],
        )
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
                r.get(7),
                r.get(8),
            )
        })
        .unwrap();
    let before_job_inc: Option<String> = db
        .query_one(
            "SELECT incumbent_digest FROM foxy_scout.scheduler_job WHERE job_id = $1",
            &[&rep_job],
        )
        .unwrap()
        .get(0);

    blocker.batch_execute("BEGIN").unwrap();
    blocker
        .query_one(
            "SELECT task_id FROM foxy_scout.scheduler_task WHERE task_id = $1 FOR UPDATE",
            &[&rep_lease.task_id],
        )
        .unwrap();

    let rep_conn = conn.clone();
    let rep_cert = cert.clone();
    let rep_handle = thread::spawn(move || {
        let mut sc = Scheduler::new(Client::connect(&rep_conn, NoTls).unwrap(), 5_000, 3).unwrap();
        sc.report(&rep_cert, rep_req)
    });

    wait_until_blocking_other_backend(&mut db, blocker_pid);
    wait_until_lease_expired(&mut blocker, &rep_lease.task_id);
    blocker.batch_execute("ROLLBACK").unwrap();

    let rep_err = rep_handle
        .join()
        .unwrap()
        .expect_err("expired blocked report must be rejected after lock wait");
    assert!(
        rep_err.contains("expired"),
        "expected expiry rejection, got: {rep_err}"
    );

    let after_rep: (Option<String>, i64, i64, i64, i64, i64, Option<String>, String, String) = db
        .query_one(
            "SELECT checkpoint_digest, checkpoint_nodes, checkpoint_pruned,
                    nodes, pruned, report_seq, last_report_digest,
                    lease_expires_at::text, updated_at::text
             FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&rep_lease.task_id],
        )
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
                r.get(7),
                r.get(8),
            )
        })
        .unwrap();
    let after_job_inc: Option<String> = db
        .query_one(
            "SELECT incumbent_digest FROM foxy_scout.scheduler_job WHERE job_id = $1",
            &[&rep_job],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        after_rep, before_rep,
        "expired blocked report must not mutate checkpoint, counters, seq, or lease"
    );
    assert_eq!(
        after_job_inc, before_job_inc,
        "expired blocked report must not mutate job incumbent"
    );

    // 3. Exact committed retry ack remains safe even after lease_expires_at becomes NULL.
    assert_eq!(sched.reap().unwrap(), 1);
    let done_job = unique("job-retry-done-safe");
    sched.submit(&done_job, "rev-1", 0, &problem).unwrap();
    let done_task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let done_lease = done_task.lease.unwrap();
    let mut done_engine =
        Engine::restore(&problem, done_task.checkpoint.as_deref().unwrap()).unwrap();
    solve_to_done(&mut done_engine);
    let comp_req = complete_report(&done_lease, 1, &done_engine, true);
    let ack = sched.report(&cert, comp_req.clone()).expect("complete succeeds");
    assert_eq!(sched.report(&cert, comp_req).expect("exact retry ack stays safe"), ack);
}

fn search_player(
    id: u64,
    age: Option<u8>,
    market_cents: Option<u64>,
    weekly_cents: Option<u64>,
    pos_fam: Option<u8>,
    fin: Option<u8>,
    pac: Option<u8>,
) -> foxy_scout::scouting::ScoutPlayer {
    let mut positions = std::collections::BTreeMap::new();
    if let Some(fam) = pos_fam {
        positions.insert("ST".to_string(), fam);
    }
    let mut attributes = std::collections::BTreeMap::new();
    if let Some(v) = fin {
        attributes.insert("Fin".to_string(), v);
    }
    if let Some(v) = pac {
        attributes.insert("Pac".to_string(), v);
    }
    foxy_scout::scouting::ScoutPlayer {
        id,
        name: format!("Player {id}"),
        age,
        market_cents,
        fee_cents: None,
        weekly_cents,
        positions,
        attributes,
        trained_clubs: None,
        trained_nations: None,
        save_local: None,
    }
}

fn sample_search_input(revision: &str, shard: u16, k: usize) -> compute_rpc::SearchInput {
    let mut weights = std::collections::BTreeMap::new();
    weights.insert("Fin".to_string(), 3);
    weights.insert("Pac".to_string(), 2);
    let query = foxy_scout::ranked_search::Query {
        revision: revision.to_string(),
        role: foxy_scout::scouting::ScoreSpec {
            version: foxy_scout::scouting::SCORE_SPEC_VERSION,
            position: "ST".to_string(),
            min_familiarity: 15,
            weights,
        },
        age_under: Some(25),
        market_under: Some(500_000),
        weekly_at_most: Some(20_000),
        usd_per_unit_micros: 1_000_000,
        k,
    };
    let players = vec![
        // Matches: score = 16*3 + 14*2 = 76
        search_player(10, Some(22), Some(400_000), Some(20_000), Some(18), Some(16), Some(14)),
        // Matches, tied score with id 10: 14*3 + 17*2 = 76 (sorts before id 10)
        search_player(5, Some(24), Some(499_999), Some(15_000), Some(15), Some(14), Some(17)),
        // Matches: score = 18*3 + 15*2 = 84 (rank 1)
        search_player(20, Some(21), Some(300_000), Some(10_000), Some(20), Some(18), Some(15)),
        // Excluded: age_under is strict (25 fails < 25)
        search_player(30, Some(25), Some(200_000), Some(10_000), Some(20), Some(20), Some(20)),
        // Excluded: market_under is strict (500_000 fails < 500_000)
        search_player(31, Some(20), Some(500_000), Some(10_000), Some(20), Some(20), Some(20)),
        // Excluded: weekly_at_most fails (20_001 > 20_000)
        search_player(32, Some(20), Some(200_000), Some(20_001), Some(20), Some(20), Some(20)),
        // Excluded: unknown age
        search_player(33, None, Some(200_000), Some(10_000), Some(20), Some(20), Some(20)),
        // Excluded: unknown market value
        search_player(34, Some(20), None, Some(10_000), Some(20), Some(20), Some(20)),
        // Excluded: unknown weekly wage
        search_player(35, Some(20), Some(200_000), None, Some(20), Some(20), Some(20)),
        // Excluded: low familiarity
        search_player(36, Some(20), Some(200_000), Some(10_000), Some(14), Some(20), Some(20)),
        // Excluded: missing weighted attribute
        search_player(37, Some(20), Some(200_000), Some(10_000), Some(20), Some(20), None),
        // Matches: lower score = 10*3 + 10*2 = 50
        search_player(40, Some(19), Some(100_000), Some(5_000), Some(17), Some(10), Some(10)),
    ];
    compute_rpc::SearchInput {
        query,
        shard,
        players,
    }
}

fn search_complete_report(
    lease: &proto::Lease,
    seq: u64,
    result_bytes: Vec<u8>,
    nodes: u64,
    pruned: u64,
) -> proto::ReportRequest {
    proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease.clone()),
        report_seq: seq,
        kind: proto::ReportKind::Complete as i32,
        counters: Some(proto::Counters { nodes, pruned }),
        upper_bound: None,
        incumbent: None,
        checkpoint: None,
        sibling_frontier: None,
        search_result: Some(result_bytes),
        error: None,
    }
}

fn search_failure_report(
    lease: &proto::Lease,
    seq: u64,
    code: &str,
    message: &str,
) -> proto::ReportRequest {
    proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease.clone()),
        report_seq: seq,
        kind: proto::ReportKind::Failure as i32,
        counters: Some(proto::Counters { nodes: 0, pruned: 0 }),
        upper_bound: None,
        incumbent: None,
        checkpoint: None,
        sibling_frontier: None,
        search_result: None,
        error: Some(proto::ErrorDetail {
            code: code.to_string(),
            message: message.to_string(),
        }),
    }
}

#[test]
fn search_submit_idempotency_conflict_and_cross_operation_rejection() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let search_job = unique("search-sub");
    let opt_job = unique("opt-sub");
    let input = sample_search_input("rev-s1", 2, 3);
    let problem = sample_problem(5);

    sched.submit_search(&search_job, 10, &input).expect("submit search");
    sched.submit_search(&search_job, 10, &input).expect("idempotent retry");

    // Conflicts on priority, revision, shard, query, players, and cross-operation reuse.
    assert!(sched.submit_search(&search_job, 11, &input).is_err());
    let mut diff_rev = input.clone();
    diff_rev.query.revision = "rev-s2".to_string();
    assert!(sched.submit_search(&search_job, 10, &diff_rev).is_err());
    let mut diff_shard = input.clone();
    diff_shard.shard = 3;
    assert!(sched.submit_search(&search_job, 10, &diff_shard).is_err());
    let mut diff_players = input.clone();
    diff_players.players.pop();
    assert!(sched.submit_search(&search_job, 10, &diff_players).is_err());
    assert!(sched.submit(&search_job, "rev-s1", 10, &problem).is_err());

    sched.submit(&opt_job, "rev-s1", 10, &problem).expect("submit opt");
    assert!(sched.submit_search(&opt_job, 10, &input).is_err());

    // Invalid inputs rejected.
    assert!(sched.submit_search("bad job id", 10, &input).is_err());
    let mut bad_ver = input.clone();
    bad_ver.query.role.version = 99;
    assert!(sched.submit_search(&unique("search-badver"), 10, &bad_ver).is_err());
    let mut bad_k = input.clone();
    bad_k.query.k = 0;
    assert!(sched.submit_search(&unique("search-badk"), 10, &bad_k).is_err());
    let mut bad_shard = input.clone();
    bad_shard.shard = 64;
    assert!(sched.submit_search(&unique("search-badshard"), 10, &bad_shard).is_err());

    // Task row has no checkpoint, no incumbent, and no upper_bound.
    let mut db = raw_client().unwrap();
    let row = db
        .query_one(
            "SELECT count(*),
                    count(*) FILTER (WHERE checkpoint IS NOT NULL OR checkpoint_digest IS NOT NULL OR upper_bound IS NOT NULL)
             FROM foxy_scout.scheduler_task
             WHERE job_id = $1",
            &[&search_job],
        )
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert_eq!(row.get::<_, i64>(1), 0);

    // Cross-operation status/summary queries are rejected.
    assert!(sched.summary(&search_job).is_err());
    assert!(sched.search_status(&opt_job).is_err());
    let st = sched.search_status(&search_job).expect("queued search status");
    assert_eq!(st.status, "queued");
    assert_eq!(st.result, None);
    assert_eq!(st.worker_id, None);
}

#[test]
fn search_capabilities_priority_isolation_fetch_and_no_split() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };

    let opt_job = unique("opt-iso");
    let search_low = unique("search-low");
    let search_high = unique("search-high");
    let input_low = sample_search_input("rev-1", 0, 3);
    let input_high = sample_search_input("rev-1", 1, 3);
    sched.submit(&opt_job, "rev-1", 5, &sample_problem(5)).unwrap();
    sched.submit_search(&search_low, 2, &input_low).unwrap();
    sched.submit_search(&search_high, 10, &input_high).unwrap();

    // Register search-only, optimizer-only, and dual-capable workers.
    let w_search = unique("w-search-only");
    let c_search = peer_fp("cert-search-only");
    let s_search = sched
        .register(&c_search, reg_req(&w_search, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;

    let w_opt = unique("w-opt-only");
    let c_opt = peer_fp("cert-opt-only");
    let s_opt = sched
        .register(&c_opt, reg_req(&w_opt, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;

    // Optimizer acquires only the optimization job (ignores higher-priority search job).
    let opt_task = unwrap_task(sched.acquire(&c_opt, acq_req(&w_opt, &s_opt, 1)).unwrap());
    assert_eq!(opt_task.lease.as_ref().unwrap().job_id, opt_job);
    assert_eq!(opt_task.operation, proto::Operation::Optimization as i32);

    // Search-only acquires highest-priority search job with no checkpoint/incumbent.
    let sh_task = unwrap_task(sched.acquire(&c_search, acq_req(&w_search, &s_search, 1)).unwrap());
    let sh_lease = sh_task.lease.clone().unwrap();
    assert_eq!(sh_lease.job_id, search_high);
    assert_eq!(sh_task.operation, proto::Operation::Search as i32);
    assert!(sh_task.checkpoint.is_none());
    assert!(sh_task.incumbent.is_none());

    // Fetch streams the exact encoded SearchInput bytes.
    let input_ref = sh_task.input.as_ref().unwrap();
    let chunk = sched
        .fetch(
            &c_search,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(sh_lease.clone()),
                sha256_hex: input_ref.sha256_hex.clone(),
                offset: 0,
                max_bytes: MAX_CHUNK_BYTES as u32,
            },
        )
        .expect("fetch search input");
    let mut asm = ChunkAssembler::new(input_ref).unwrap();
    assert!(asm.push(&chunk).unwrap());
    let decoded = compute_rpc::decode_search_input(&asm.finish().unwrap(), &input_ref.sha256_hex).unwrap();
    assert_eq!(decoded, input_high);

    // Forged peer cannot fetch search input.
    assert!(sched
        .fetch(
            &c_opt,
            proto::FetchChunkRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(sh_lease.clone()),
                sha256_hex: input_ref.sha256_hex.clone(),
                offset: 0,
                max_bytes: 128,
            },
        )
        .is_err());

    // Search status reports running with active worker_id.
    let running_st = sched.search_status(&search_high).unwrap();
    assert_eq!(running_st.status, "running");
    assert_eq!(running_st.result, None);
    assert_eq!(running_st.worker_id.as_deref(), Some(w_search.as_str()));

    // Finish search_high; remaining jobs are search_low (prio 2) and no opt queued.
    let res_high = foxy_scout::ranked_search::search_shard(&input_high.query, input_high.shard, &input_high.players).unwrap();
    let bytes_high = compute_rpc::encode_search_result(&res_high).unwrap();
    sched
        .report(&c_search, search_complete_report(&sh_lease, 1, bytes_high, res_high.scanned, 0))
        .unwrap();

    // Dual-capable worker with capacity 2 picks up search_low and sees priority ordering.
    let w_dual = unique("w-dual");
    let c_dual = peer_fp("cert-dual");
    let s_dual = sched
        .register(
            &c_dual,
            reg_req(&w_dual, vec![proto::Operation::Optimization, proto::Operation::Search], 2),
        )
        .unwrap()
        .session_id;
    let opt_low = unique("opt-low");
    sched.submit(&opt_low, "rev-1", 1, &sample_problem(5)).unwrap();
    let dual_1 = unwrap_task(sched.acquire(&c_dual, acq_req(&w_dual, &s_dual, 2)).unwrap());
    assert_eq!(dual_1.lease.as_ref().unwrap().job_id, search_low);
    let dual_2 = unwrap_task(sched.acquire(&c_dual, acq_req(&w_dual, &s_dual, 1)).unwrap());
    assert_eq!(dual_2.lease.as_ref().unwrap().job_id, opt_low);
    assert!(unwrap_idle(sched.acquire(&c_dual, acq_req(&w_dual, &s_dual, 1)).unwrap()) > 0);

    // Search-only idle worker must NOT trigger split on busy opt_job.
    unwrap_idle(sched.acquire(&c_search, acq_req(&w_search, &s_search, 1)).unwrap());
    let hb_opt = sched
        .heartbeat(&c_opt, hb_req(&w_opt, &s_opt, vec![(opt_task.lease.unwrap(), 1, 0)]))
        .unwrap();
    assert!(!hb_opt.directives[0].split);

    // Cancel opt jobs so only search_low is running; idle optimizer/dual must NOT split search_low.
    sched.cancel(&opt_job).unwrap();
    sched.cancel(&opt_low).unwrap();
    let w_opt2 = unique("w-opt-idle");
    let c_opt2 = peer_fp("cert-opt-idle");
    let s_opt2 = sched
        .register(&c_opt2, reg_req(&w_opt2, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    unwrap_idle(sched.acquire(&c_opt2, acq_req(&w_opt2, &s_opt2, 1)).unwrap());

    // Even if split_requested were manually flipped in DB, search heartbeat never emits split=true.
    let sl_lease = dual_1.lease.unwrap();
    let mut db = raw_client().unwrap();
    let split_flag: bool = db
        .query_one(
            "SELECT split_requested FROM foxy_scout.scheduler_task WHERE task_id = $1",
            &[&sl_lease.task_id],
        )
        .unwrap()
        .get(0);
    assert!(!split_flag, "search task must never receive split_requested=true");
    db.execute(
        "UPDATE foxy_scout.scheduler_task SET split_requested = true WHERE task_id = $1",
        &[&sl_lease.task_id],
    )
    .unwrap();
    let hb_search = sched
        .heartbeat(&c_dual, hb_req(&w_dual, &s_dual, vec![(sl_lease, 5, 0)]))
        .unwrap();
    assert!(!hb_search.directives[0].split);
    assert!(hb_search.directives[0].incumbent.is_none());
}

#[test]
fn search_complete_validation_exact_retry_and_stored_integrity() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };

    let job_id = unique("search-val");
    let input = sample_search_input("rev-val", 4, 3);
    sched.submit_search(&job_id, 0, &input).unwrap();

    let w = unique("w-search-val");
    let c = peer_fp("cert-search-val");
    let sid = sched
        .register(&c, reg_req(&w, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&c, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();

    let valid = foxy_scout::ranked_search::search_shard(&input.query, input.shard, &input.players).unwrap();
    assert_eq!(valid.matched, 4);
    assert_eq!(valid.hits.len(), 3);
    assert_eq!(valid.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![20, 5, 10]);

    // Reject non-Complete/Failure report kinds on search task.
    let problem = sample_problem(4);
    let eng = Engine::new(&problem).unwrap();
    let (cp_bytes, _) = compute_rpc::encode_checkpoint(&eng).unwrap();
    let (sol_bytes, _) = compute_rpc::encode_solution(&Solution {
        ids: vec![1, 2],
        fee_cents: 1,
        weekly_cents: 1,
        club_count: 0,
        association_count: 0,
        score: 1,
    })
    .unwrap();
    assert!(sched
        .report(
            &c,
            proto::ReportRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease.clone()),
                report_seq: 1,
                kind: proto::ReportKind::Checkpoint as i32,
                counters: Some(proto::Counters { nodes: 1, pruned: 0 }),
                upper_bound: None,
                incumbent: None,
                checkpoint: Some(cp_bytes.clone()),
                sibling_frontier: None,
                search_result: None,
                error: None,
            },
        )
        .is_err());

    // Reject Complete with missing search_result or with optimization fields.
    assert!(sched
        .report(
            &c,
            proto::ReportRequest {
                protocol_version: PROTOCOL_VERSION,
                lease: Some(lease.clone()),
                report_seq: 1,
                kind: proto::ReportKind::Complete as i32,
                counters: Some(proto::Counters { nodes: valid.scanned, pruned: 0 }),
                upper_bound: None,
                incumbent: None,
                checkpoint: None,
                sibling_frontier: None,
                search_result: None,
                error: None,
            },
        )
        .is_err());
    let valid_bytes = compute_rpc::encode_search_result(&valid).unwrap();
    for bad_req in [
        {
            let mut r = search_complete_report(&lease, 1, valid_bytes.clone(), valid.scanned, 0);
            r.checkpoint = Some(cp_bytes.clone());
            r
        },
        {
            let mut r = search_complete_report(&lease, 1, valid_bytes.clone(), valid.scanned, 0);
            r.incumbent = Some(sol_bytes.clone());
            r
        },
        {
            let mut r = search_complete_report(&lease, 1, valid_bytes.clone(), valid.scanned, 0);
            r.upper_bound = Some(100);
            r
        },
    ] {
        assert!(sched.report(&c, bad_req).is_err());
    }

    // Reject corrupt envelope, wrong scope/counts/counters/ordering/membership/score/filters.
    assert!(sched
        .report(&c, search_complete_report(&lease, 1, b"{not-json".to_vec(), valid.scanned, 0))
        .is_err());

    let bad_version = b"{\"version\":99,\"payload\":{}}".to_vec();
    assert!(sched
        .report(&c, search_complete_report(&lease, 1, bad_version, valid.scanned, 0))
        .is_err());

    // Wrong counters.
    assert!(sched
        .report(&c, search_complete_report(&lease, 1, valid_bytes.clone(), valid.scanned - 1, 0))
        .is_err());
    assert!(sched
        .report(&c, search_complete_report(&lease, 1, valid_bytes.clone(), valid.scanned, 1))
        .is_err());

    let bad_cases = vec![
        // Wrong revision
        {
            let mut r = valid.clone();
            r.revision = "other-rev".to_string();
            r
        },
        // Wrong shard
        {
            let mut r = valid.clone();
            r.shard = 5;
            r
        },
        // Wrong query digest
        {
            let mut r = valid.clone();
            r.query_digest = compute_rpc::sha256_hex(b"wrong");
            r
        },
        // Wrong scanned count
        {
            let mut r = valid.clone();
            r.scanned += 1;
            r
        },
        // Truncated hits (partial result)
        {
            let mut r = valid.clone();
            r.hits.pop();
            r
        },
        // Wrong matched count vs hits len
        {
            let mut r = valid.clone();
            r.matched = 2;
            r
        },
        // Out-of-order tie break (id 10 before id 5)
        {
            let mut r = valid.clone();
            r.hits.swap(1, 2);
            r
        },
        // Duplicate hit id
        {
            let mut r = valid.clone();
            r.hits[2] = r.hits[1].clone();
            r
        },
        // Hit not in shard
        {
            let mut r = valid.clone();
            r.hits[2] = foxy_scout::ranked_search::Hit { id: 999, score: 1 };
            r
        },
        // Hit fails age_under predicate (id 30 has age 25)
        {
            let mut r = valid.clone();
            r.hits[2] = foxy_scout::ranked_search::Hit { id: 30, score: 100 };
            r.hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
            r
        },
        // Hit fails market_under predicate (id 31 has market 500_000)
        {
            let mut r = valid.clone();
            r.hits[2] = foxy_scout::ranked_search::Hit { id: 31, score: 100 };
            r.hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
            r
        },
        // Hit fails weekly_at_most predicate (id 32 has weekly 20_001)
        {
            let mut r = valid.clone();
            r.hits[2] = foxy_scout::ranked_search::Hit { id: 32, score: 100 };
            r.hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
            r
        },
        // Hit lacks familiarity (id 36)
        {
            let mut r = valid.clone();
            r.hits[2] = foxy_scout::ranked_search::Hit { id: 36, score: 100 };
            r.hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
            r
        },
        // Hit has wrong score for id 10 (76 reported as 77)
        {
            let mut r = valid.clone();
            r.hits[2].score = 77;
            r
        },
    ];

    for bad in bad_cases {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "version": 1u16,
            "payload": bad,
        }))
        .unwrap();
        assert!(
            sched
                .report(&c, search_complete_report(&lease, 1, bytes, bad.scanned, 0))
                .is_err(),
            "malformed/invalid search result must be rejected: {bad:?}"
        );
    }

    // Job must still be running with no stored result after all rejected reports.
    let still_running = sched.search_status(&job_id).unwrap();
    assert_eq!(still_running.status, "running");
    assert_eq!(still_running.result, None);

    // Valid report succeeds and stores result atomically.
    let req_ok = search_complete_report(&lease, 1, valid_bytes, valid.scanned, 0);
    let ack = sched.report(&c, req_ok.clone()).expect("valid search complete");
    assert_eq!(ack.accepted_seq, 1);

    // Exact retry returns identical ack; changed replay is rejected.
    assert_eq!(sched.report(&c, req_ok).expect("exact retry"), ack);
    let mut changed_replay = search_complete_report(&lease, 1, compute_rpc::encode_search_result(&valid).unwrap(), valid.scanned, 0);
    changed_replay.counters = Some(proto::Counters { nodes: valid.scanned + 1, pruned: 0 });
    assert!(sched.report(&c, changed_replay).is_err());

    let done = sched.search_status(&job_id).unwrap();
    assert_eq!(done.status, "done");
    assert_eq!(done.result, Some(valid.clone()));
    assert_eq!(done.worker_id.as_deref(), Some(w.as_str()));
    assert!(sched.summary(&job_id).is_err());

    // Reject search_result on an optimization job.
    let opt_job = unique("opt-reject-sr");
    sched.submit(&opt_job, "rev-val", 0, &problem).unwrap();
    let w_o = unique("w-opt-sr");
    let c_o = peer_fp("cert-opt-sr");
    let s_o = sched
        .register(&c_o, reg_req(&w_o, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let t_o = unwrap_task(sched.acquire(&c_o, acq_req(&w_o, &s_o, 1)).unwrap());
    let l_o = t_o.lease.unwrap();
    assert!(sched
        .report(
            &c_o,
            search_complete_report(&l_o, 1, compute_rpc::encode_search_result(&valid).unwrap(), valid.scanned, 0),
        )
        .is_err());

    // Corrupt stored result bytes -> search_status detects digest mismatch.
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_job SET search_result = $2 WHERE job_id = $1",
        &[&job_id, &b"corrupted".to_vec()],
    )
    .unwrap();
    let err = sched.search_status(&job_id).expect_err("corrupt digest must fail");
    assert!(err.contains("digest"), "unexpected error: {err}");

    // Missing result on done job -> rejected.
    db.execute(
        "UPDATE foxy_scout.scheduler_job SET search_result = NULL, search_result_digest = NULL WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();
    assert!(sched.search_status(&job_id).is_err());
}

#[test]
fn search_failure_retry_backoff_stale_report_cancel_and_reap() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 2) else {
        return;
    };

    let job_id = unique("search-retry");
    let input = sample_search_input("rev-r1", 0, 2);
    sched.submit_search(&job_id, 0, &input).unwrap();

    let w1 = unique("w-sr-1");
    let c1 = peer_fp("cert-sr-1");
    let s1 = sched
        .register(&c1, reg_req(&w1, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;
    let t1 = unwrap_task(sched.acquire(&c1, acq_req(&w1, &s1, 1)).unwrap());
    let l1 = t1.lease.unwrap();
    assert_eq!(l1.generation, 1);

    // Non-terminal failure requeues with backoff.
    let fail1 = search_failure_report(&l1, 1, "transient", "simulated worker failure");
    let ack1 = sched.report(&c1, fail1.clone()).expect("first failure requeues");
    assert_eq!(ack1.accepted_seq, 1);
    assert_eq!(sched.report(&c1, fail1).expect("exact failure retry"), ack1);

    let st_q = sched.search_status(&job_id).unwrap();
    assert_eq!(st_q.status, "queued");
    assert_eq!(st_q.result, None);
    assert_eq!(st_q.worker_id, None);

    // Advance past backoff so attempt 2 can be acquired.
    let mut db = raw_client().unwrap();
    db.execute(
        "UPDATE foxy_scout.scheduler_task SET available_at = now() - interval '10 seconds' WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();

    let w2 = unique("w-sr-2");
    let c2 = peer_fp("cert-sr-2");
    let s2 = sched
        .register(&c2, reg_req(&w2, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;
    let t2 = unwrap_task(sched.acquire(&c2, acq_req(&w2, &s2, 1)).unwrap());
    let l2 = t2.lease.unwrap();
    assert_eq!(l2.generation, 2);

    // Stale completion from generation 1 is rejected.
    let valid = foxy_scout::ranked_search::search_shard(&input.query, input.shard, &input.players).unwrap();
    let valid_bytes = compute_rpc::encode_search_result(&valid).unwrap();
    assert!(sched
        .report(&c1, search_complete_report(&l1, 1, valid_bytes.clone(), valid.scanned, 0))
        .is_err());

    // Terminal failure on final attempt marks job failed and records worker_id.
    let fail2 = search_failure_report(&l2, 1, "fatal", "second failure exhausts attempts");
    sched.report(&c2, fail2).expect("second failure terminates job");
    let st_fail = sched.search_status(&job_id).unwrap();
    assert_eq!(st_fail.status, "failed");
    assert_eq!(st_fail.result, None);
    assert_eq!(st_fail.worker_id.as_deref(), Some(w2.as_str()));

    // Cancelled search job rejects late completion.
    let cancel_job = unique("search-cancel");
    sched.submit_search(&cancel_job, 0, &input).unwrap();
    let tc = unwrap_task(sched.acquire(&c2, acq_req(&w2, &s2, 1)).unwrap());
    let lc = tc.lease.unwrap();
    sched.cancel(&cancel_job).unwrap();
    sched.cancel(&cancel_job).expect("idempotent cancel");
    assert!(sched
        .report(&c2, search_complete_report(&lc, 1, valid_bytes, valid.scanned, 0))
        .is_err());
    let st_cancel = sched.search_status(&cancel_job).unwrap();
    assert_eq!(st_cancel.status, "cancelled");
    assert_eq!(st_cancel.result, None);
    assert_eq!(st_cancel.worker_id, None);
}

#[test]
fn live_compatible_worker_count_filters_capabilities_score_version_staleness_and_exclusion() {
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let mut db = raw_client().unwrap();
    disposable_pg::truncate_scheduler_tables(&mut db);

    let wa = unique("live-a");
    let wb = unique("live-b");
    let wc = unique("live-c");
    let ca = peer_fp("cert-live-a");
    let cb = peer_fp("cert-live-b");
    let cc = peer_fp("cert-live-c");

    // wa: search + opt; wb: opt only; wc: search only.
    let sa = sched
        .register(
            &ca,
            reg_req(
                &wa,
                vec![proto::Operation::Optimization, proto::Operation::Search],
                1,
            ),
        )
        .unwrap()
        .session_id;
    let _sb = sched
        .register(&cb, reg_req(&wb, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let sc = sched
        .register(&cc, reg_req(&wc, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;

    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Search, SCORE_VERSION, None)
            .unwrap(),
        2
    );
    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Search, SCORE_VERSION, Some(&wa))
            .unwrap(),
        1
    );
    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Optimization, SCORE_VERSION, None)
            .unwrap(),
        2
    );
    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Search, SCORE_VERSION + 1, None)
            .unwrap(),
        0
    );

    // Backdate wc's last_heartbeat_at beyond TTL -> stale and excluded from count.
    db.execute(
        "UPDATE foxy_scout.scheduler_session
         SET last_heartbeat_at = clock_timestamp() - interval '60 seconds'
         WHERE session_id = $1",
        &[&sc],
    )
    .unwrap();
    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Search, SCORE_VERSION, None)
            .unwrap(),
        1
    );

    // Idle acquire refreshes last_heartbeat_at so wc becomes live again.
    let _ = sched.acquire(&cc, acq_req(&wc, &sc, 1)).unwrap();
    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Search, SCORE_VERSION, None)
            .unwrap(),
        2
    );

    // Keep wa fenced out by replacing its session? Still 1 active session per worker.
    let _sa2 = sched
        .register(&ca, reg_req(&wa, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;
    assert_ne!(sa, _sa2);
    assert_eq!(
        sched
            .live_compatible_worker_count(proto::Operation::Search, SCORE_VERSION, None)
            .unwrap(),
        2
    );
}

#[test]
fn submit_search_excluding_enforces_owner_exclusion_and_idempotency() {
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let mut db = raw_client().unwrap();
    disposable_pg::truncate_scheduler_tables(&mut db);

    let w1 = unique("ex-w1");
    let w2 = unique("ex-w2");
    let c1 = peer_fp("cert-ex-w1");
    let c2 = peer_fp("cert-ex-w2");
    let s1 = sched
        .register(&c1, reg_req(&w1, vec![proto::Operation::Search], 2))
        .unwrap()
        .session_id;
    let s2 = sched
        .register(&c2, reg_req(&w2, vec![proto::Operation::Search], 2))
        .unwrap()
        .session_id;

    let input = sample_search_input("rev-ex", 1, 3);
    let job_id = unique("job-ex");
    sched
        .submit_search_excluding(&job_id, 5, &input, Some(&w1))
        .expect("submit excluded search job");

    // Exact repeat is idempotent; differing exclusion conflicts.
    sched
        .submit_search_excluding(&job_id, 5, &input, Some(&w1))
        .expect("idempotent excluded submit");
    assert!(sched.submit_search(&job_id, 5, &input).is_err());
    assert!(sched
        .submit_search_excluding(&job_id, 5, &input, Some(&w2))
        .is_err());

    // Excluded worker cannot claim the job even with available capacity.
    let acq1 = sched.acquire(&c1, acq_req(&w1, &s1, 2)).unwrap();
    assert!(matches!(
        acq1.outcome,
        Some(proto::acquire_response::Outcome::IdleBackoffMs(_))
    ));

    // Compatible non-excluded worker claims it immediately.
    let task = unwrap_task(sched.acquire(&c2, acq_req(&w2, &s2, 2)).unwrap());
    assert_eq!(task.lease.unwrap().job_id, job_id);
}

#[test]
fn metrics_mixed_capabilities_expired_session_queue_vs_leased_and_zero_capacity() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(5_000, 3) else {
        return;
    };
    let mut db = raw_client().unwrap();

    // Zero capacity with queued optimization and search jobs.
    let opt1 = unique("m-opt-1");
    let opt2 = unique("m-opt-2");
    let srch1 = unique("m-srch-1");
    sched.submit(&opt1, "rev-m1", 10, &sample_problem(5)).unwrap();
    sched.submit(&opt2, "rev-m1", 5, &sample_problem(5)).unwrap();
    sched
        .submit_search(&srch1, 8, &sample_search_input("rev-m1", 0, 2))
        .unwrap();

    let m0 = sched.metrics().expect("metrics with zero workers");
    assert_eq!(m0.workers.len(), 0);
    assert_eq!(m0.queued, 3);
    assert_eq!(m0.leased, 0);
    assert_eq!(m0.capacity, 0);
    assert_eq!(m0.available, 0);
    assert_eq!(m0.desired_extra_workers, 3);

    // One dual-capability worker with capacity 1 must NOT be double-counted across opt and search.
    let w_dual = unique("w-m-dual");
    let c_dual = peer_fp("cert-m-dual");
    let s_dual = sched
        .register(
            &c_dual,
            reg_req(
                &w_dual,
                vec![proto::Operation::Optimization, proto::Operation::Search],
                1,
            ),
        )
        .unwrap()
        .session_id;
    let m1 = sched.metrics().expect("metrics with idle dual worker");
    assert_eq!(m1.workers.len(), 1);
    assert_eq!(m1.workers[0].worker_id, w_dual);
    assert!(m1.workers[0].live);
    assert_eq!(m1.workers[0].capacity, 1);
    assert_eq!(m1.workers[0].leased, 0);
    assert_eq!(
        m1.workers[0].capabilities,
        vec!["optimization".to_string(), "search".to_string()]
    );
    assert_eq!(m1.capacity, 1);
    assert_eq!(m1.available, 1);
    // 2 opt + 1 search = 3 ready; 1 dual spare slot covers 1, leaving 2 extra needed.
    assert_eq!(m1.desired_extra_workers, 2);

    // Dual worker acquires highest-priority job (opt1): queued=2, leased=1, available=0, desired=2.
    let task1 = unwrap_task(sched.acquire(&c_dual, acq_req(&w_dual, &s_dual, 1)).unwrap());
    assert_eq!(task1.lease.as_ref().unwrap().job_id, opt1);
    let m2 = sched.metrics().expect("metrics with leased dual worker");
    assert_eq!(m2.queued, 2);
    assert_eq!(m2.leased, 1);
    assert_eq!(m2.capacity, 1);
    assert_eq!(m2.available, 0);
    assert_eq!(m2.desired_extra_workers, 2);
    assert_eq!(m2.workers[0].leased, 1);

    // Register search-only (cap 1) and opt-only (cap 2), then expire the opt-only session.
    let w_srch = unique("w-m-srch");
    let c_srch = peer_fp("cert-m-srch");
    let _s_srch = sched
        .register(&c_srch, reg_req(&w_srch, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;

    let w_opt_dead = unique("w-m-opt-dead");
    let c_opt_dead = peer_fp("cert-m-opt-dead");
    let s_opt_dead = sched
        .register(
            &c_opt_dead,
            reg_req(&w_opt_dead, vec![proto::Operation::Optimization], 2),
        )
        .unwrap()
        .session_id;
    db.execute(
        "UPDATE foxy_scout.scheduler_session
         SET last_heartbeat_at = clock_timestamp() - interval '60 seconds'
         WHERE session_id = $1",
        &[&s_opt_dead],
    )
    .unwrap();

    // Put opt2 in future backoff: still counted in queued, NOT in ready backlog for desired_extra_workers.
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = clock_timestamp() + interval '60 seconds'
         WHERE job_id = $1",
        &[&opt2],
    )
    .unwrap();

    let m3 = sched.metrics().expect("metrics with expired opt worker and backoff task");
    assert_eq!(m3.workers.len(), 3);
    let dead = m3.workers.iter().find(|w| w.worker_id == w_opt_dead).unwrap();
    assert!(!dead.live);
    assert!(dead.heartbeat_age_ms >= 50_000);
    assert_eq!(dead.capacity, 2);
    assert_eq!(dead.leased, 0);
    // Live capacity = dual(1) + srch(1) = 2; dead worker(2) excluded.
    assert_eq!(m3.capacity, 2);
    // Live available = dual(0) + srch(1) = 1.
    assert_eq!(m3.available, 1);
    // Ready backlog: srch1 only (opt2 is in backoff), covered by search-only spare(1).
    assert_eq!(m3.queued, 2);
    assert_eq!(m3.leased, 1);
    assert_eq!(m3.desired_extra_workers, 0);

    // Put opt2 back to ready: opt2 has no live opt spare -> desired_extra_workers = 1.
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = clock_timestamp() - interval '1 second'
         WHERE job_id = $1",
        &[&opt2],
    )
    .unwrap();
    let m4 = sched.metrics().expect("metrics with ready opt2");
    assert_eq!(m4.desired_extra_workers, 1);

    // Fencing a worker replaces its active session so only active sessions appear.
    let _s_dual_2 = sched
        .register(
            &c_dual,
            reg_req(
                &w_dual,
                vec![proto::Operation::Optimization, proto::Operation::Search],
                1,
            ),
        )
        .unwrap()
        .session_id;
    let m5 = sched.metrics().expect("metrics after fencing");
    assert_eq!(m5.workers.iter().filter(|w| w.worker_id == w_dual).count(), 1);
}

#[test]
fn metrics_replay_dedup_retry_expiry_history_ordering_completed_and_privacy() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(1_000, 2) else {
        return;
    };
    let mut db = raw_client().unwrap();

    let job_id = unique("m-hist-job");
    // Equal-score tie problem: [1, 2] and [3, 4] both score 100; [1, 2] < [3, 4] lex.
    let problem = Problem {
        slots: 2,
        candidates: vec![
            Candidate {
                id: 1,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(50), Some(10)],
            },
            Candidate {
                id: 2,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(10), Some(50)],
            },
            Candidate {
                id: 3,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(50), Some(10)],
            },
            Candidate {
                id: 4,
                fee_cents: Some(100),
                weekly_cents: Some(10),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(10), Some(50)],
            },
        ],
        fee_cap: 300,
        weekly_cap: 50,
        min_club: 0,
        min_association: 0,
    };
    sched.submit(&job_id, "rev-hist", 5, &problem).unwrap();
    // Clear initial greedy incumbent for exact history sequence assertions.
    db.execute(
        "UPDATE foxy_scout.scheduler_job
         SET incumbent = NULL, incumbent_digest = NULL, incumbent_score = NULL
         WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();

    let worker = unique("w-m-hist");
    let cert = peer_fp("cert-m-hist");
    let sid = sched
        .register(&cert, reg_req(&worker, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&worker, &sid, 1)).unwrap());
    let lease1 = task.lease.clone().unwrap();
    let mut engine =
        compute_rpc::decode_checkpoint(&problem, task.checkpoint.as_deref().unwrap(), &compute_rpc::sha256_hex(task.checkpoint.as_deref().unwrap()))
            .unwrap();

    let sol_20 = optimizer::evaluate(&problem, &[2, 1]).unwrap();
    let sol_100_high = optimizer::evaluate(&problem, &[3, 4]).unwrap();
    let sol_100_low = optimizer::evaluate(&problem, &[1, 2]).unwrap();
    let (b_20, _) = compute_rpc::encode_solution(&sol_20).unwrap();
    let (b_100_high, _) = compute_rpc::encode_solution(&sol_100_high).unwrap();
    let (b_100_low, _) = compute_rpc::encode_solution(&sol_100_low).unwrap();

    // seq 1: Improve without checkpoint -> score 20 recorded, checkpoint_count stays 0.
    let imp1 = make_report(
        &lease1,
        1,
        proto::ReportKind::Improve,
        0,
        0,
        None,
        Some(b_20.clone()),
        None,
        None,
        None,
    );
    sched.report(&cert, imp1.clone()).unwrap();
    // Exact replay of seq 1 must NOT duplicate history or checkpoints.
    sched.report(&cert, imp1).unwrap();

    // seq 2: Improve to 100 [3,4] -> history adds 100.
    let imp2 = make_report(
        &lease1,
        2,
        proto::ReportKind::Improve,
        0,
        0,
        None,
        Some(b_100_high.clone()),
        None,
        None,
        None,
    );
    sched.report(&cert, imp2).unwrap();

    // seq 3: Worse incumbent (20) ignored -> history unchanged.
    let imp3 = make_report(
        &lease1,
        3,
        proto::ReportKind::Improve,
        0,
        0,
        None,
        Some(b_20),
        None,
        None,
        None,
    );
    sched.report(&cert, imp3).unwrap();

    // seq 4: Lex-better tie [1,2] (score 100) replaces [3,4] -> history records 100 again.
    let imp4 = make_report(
        &lease1,
        4,
        proto::ReportKind::Improve,
        0,
        0,
        None,
        Some(b_100_low),
        None,
        None,
        None,
    );
    sched.report(&cert, imp4.clone()).unwrap();
    // Exact replay of lex tie must NOT duplicate history entry.
    sched.report(&cert, imp4).unwrap();

    // seq 5: Same [3,4] (worse lex tie) ignored -> history unchanged.
    let imp5 = make_report(
        &lease1,
        5,
        proto::ReportKind::Improve,
        0,
        0,
        None,
        Some(b_100_high),
        None,
        None,
        None,
    );
    sched.report(&cert, imp5).unwrap();

    // seq 6: Checkpoint report -> checkpoint_count becomes 1.
    engine.advance(2).unwrap();
    let cp6 = cp_report(&lease1, 6, &engine, None);
    sched.report(&cert, cp6.clone()).unwrap();
    // Exact replay of checkpoint must NOT double-count checkpoints.
    sched.report(&cert, cp6).unwrap();

    // Expire lease 1 and reap -> expiries = 1, retries still 0 until re-acquired.
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET lease_expires_at = clock_timestamp() - interval '1 second'
         WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();
    assert_eq!(sched.reap().unwrap(), 1);
    assert_eq!(sched.reap().unwrap(), 0); // repeated reap does not double-count expiry

    let m_after_reap = sched.metrics().unwrap();
    let j_reap = m_after_reap.jobs.iter().find(|j| j.job_id == job_id).unwrap();
    assert_eq!(j_reap.expiries, 1);
    assert_eq!(j_reap.retries, 0);
    assert_eq!(j_reap.checkpoints, 1);
    let sum_reap = sched.summary(&job_id).unwrap();
    assert_eq!(j_reap.status, sum_reap.status);
    assert_eq!(j_reap.nodes, sum_reap.nodes);
    assert_eq!(j_reap.pruned, sum_reap.pruned);
    assert_eq!(j_reap.queued, sum_reap.queued);
    assert_eq!(j_reap.leased, sum_reap.leased);
    assert_eq!(j_reap.done, sum_reap.done);
    assert_eq!(j_reap.upper_bound, sum_reap.upper_bound);
    assert_eq!(j_reap.incumbent_score, sum_reap.best.as_ref().map(|b| b.score));

    // Allow immediate re-acquire (attempt 2 -> retries = 1) and finish to optimal.
    db.execute(
        "UPDATE foxy_scout.scheduler_task
         SET available_at = clock_timestamp() - interval '1 second'
         WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();
    let task2 = unwrap_task(sched.acquire(&cert, acq_req(&worker, &sid, 1)).unwrap());
    let lease2 = task2.lease.unwrap();
    assert_eq!(lease2.generation, 2);
    let mut engine2 =
        compute_rpc::decode_checkpoint(&problem, task2.checkpoint.as_deref().unwrap(), &compute_rpc::sha256_hex(task2.checkpoint.as_deref().unwrap()))
            .unwrap();
    solve_to_done(&mut engine2);
    let done_rep = complete_report(&lease2, 1, &engine2, true);
    sched.report(&cert, done_rep.clone()).unwrap();
    // Exact replay of Complete must NOT double-count checkpoints.
    sched.report(&cert, done_rep).unwrap();

    // Verify completed optimization job metrics match summary() exactly.
    let m_done = sched.metrics().unwrap();
    let j_done = m_done.jobs.iter().find(|j| j.job_id == job_id).unwrap();
    let sum_done = sched.summary(&job_id).unwrap();
    assert_eq!(j_done.operation, "optimization");
    assert_eq!(j_done.status, "optimal");
    assert_eq!(j_done.status, sum_done.status);
    assert_eq!(j_done.retries, 1);
    assert_eq!(j_done.expiries, 1);
    assert_eq!(j_done.checkpoints, 2); // cp2 + complete
    assert_eq!(j_done.nodes, sum_done.nodes);
    assert_eq!(j_done.pruned, sum_done.pruned);
    assert_eq!(j_done.done, 1);
    assert_eq!(j_done.queued, 0);
    assert_eq!(j_done.leased, 0);
    assert_eq!(j_done.incumbent_score, Some(100));
    assert_eq!(j_done.upper_bound, Some(100));
    let scores: Vec<i64> = j_done.history.iter().map(|p| p.score).collect();
    assert_eq!(scores, vec![20, 100, 100]);
    for pair in j_done.history.windows(2) {
        assert!(pair[0].seq < pair[1].seq);
        assert!(pair[0].at_ms <= pair[1].at_ms);
    }

    // Completed search job matches search_status().
    let srch_job = unique("m-srch-done");
    let srch_input = sample_search_input("rev-hist", 0, 2);
    sched.submit_search(&srch_job, 0, &srch_input).unwrap();
    let sw = unique("w-m-srch-done");
    let scert = peer_fp("cert-m-srch-done");
    let ssid = sched
        .register(&scert, reg_req(&sw, vec![proto::Operation::Search], 1))
        .unwrap()
        .session_id;
    let stask = unwrap_task(sched.acquire(&scert, acq_req(&sw, &ssid, 1)).unwrap());
    let slease = stask.lease.unwrap();
    let svalid =
        foxy_scout::ranked_search::search_shard(&srch_input.query, srch_input.shard, &srch_input.players)
            .unwrap();
    let sbytes = compute_rpc::encode_search_result(&svalid).unwrap();
    sched
        .report(
            &scert,
            search_complete_report(&slease, 1, sbytes, svalid.scanned, 0),
        )
        .unwrap();

    let m_final = sched.metrics().unwrap();
    let sj = m_final.jobs.iter().find(|j| j.job_id == srch_job).unwrap();
    let st = sched.search_status(&srch_job).unwrap();
    assert_eq!(sj.operation, "search");
    assert_eq!(sj.status, st.status);
    assert_eq!(sj.status, "done");
    assert_eq!(sj.nodes, svalid.scanned);
    assert_eq!(sj.pruned, 0);
    assert_eq!(sj.checkpoints, 0);
    assert_eq!(sj.incumbent_score, None);
    assert_eq!(sj.upper_bound, None);
    assert!(sj.history.is_empty());

    // Privacy check: serialized JSON must contain no session IDs, cert fingerprints,
    // raw inputs, paths, DSNs, credentials, or error messages.
    let json = serde_json::to_string(&m_final).expect("serialize ClusterMetrics");
    for forbidden in [
        sid.as_str(),
        ssid.as_str(),
        cert.as_str(),
        scert.as_str(),
        "session_id",
        "cert_fingerprint",
        "input_bytes",
        "checkpoint",
        "error_message",
        "postgres://",
        "postgresql://",
        "FSS_DATABASE_URL",
        "fee_cents",
        "weekly_cents",
        "Player",
        "rev-hist",
        "/tmp/",
        "candidates",
    ] {
        // Note: "checkpoints" is an allowed aggregate count key, so check exact forbidden key.
        if forbidden == "checkpoint" {
            assert!(
                !json.contains("\"checkpoint\""),
                "metrics JSON leaked forbidden key \"checkpoint\": {json}"
            );
        } else {
            assert!(
                !json.contains(forbidden),
                "metrics JSON leaked forbidden substring {forbidden:?}: {json}"
            );
        }
    }

    // Incumbent history caps at last 32 points chronologically and cascades on job delete.
    for i in 1..=40i64 {
        db.execute(
            "INSERT INTO foxy_scout.scheduler_incumbent_history (job_id, recorded_at, score)
             VALUES ($1, clock_timestamp(), $2)",
            &[&job_id, &(1000 + i)],
        )
        .unwrap();
    }
    let m_capped = sched.metrics().unwrap();
    let j_capped = m_capped.jobs.iter().find(|j| j.job_id == job_id).unwrap();
    assert_eq!(j_capped.history.len(), 32);
    let expected_scores: Vec<i64> = (1009..=1040).collect();
    let actual_scores: Vec<i64> = j_capped.history.iter().map(|p| p.score).collect();
    assert_eq!(actual_scores, expected_scores);

    db.execute(
        "DELETE FROM foxy_scout.scheduler_task WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();
    db.execute(
        "DELETE FROM foxy_scout.scheduler_job WHERE job_id = $1",
        &[&job_id],
    )
    .unwrap();
    let remaining_hist: i64 = db
        .query_one(
            "SELECT count(*) FROM foxy_scout.scheduler_incumbent_history WHERE job_id = $1",
            &[&job_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(remaining_hist, 0);
}

#[test]
fn metrics_split_checkpoint_replay_infeasible_and_50_job_cap() {
    reset_scheduler_tables();
    let Some(mut sched) = make_scheduler(30_000, 3) else {
        return;
    };

    // Split checkpoint save counts once and exact split replay does not double-count.
    let split_job = unique("m-split");
    let problem = splittable_problem();
    sched.submit(&split_job, "rev-sp", 10, &problem).unwrap();

    let w = unique("w-m-split");
    let cert = peer_fp("cert-m-split");
    let sid = sched
        .register(&cert, reg_req(&w, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let task = unwrap_task(sched.acquire(&cert, acq_req(&w, &sid, 1)).unwrap());
    let lease = task.lease.unwrap();
    let mut engine = compute_rpc::decode_checkpoint(
        &problem,
        task.checkpoint.as_deref().unwrap(),
        &compute_rpc::sha256_hex(task.checkpoint.as_deref().unwrap()),
    )
    .unwrap();
    let (retained, sibling) = loop {
        let p = engine.advance(1).unwrap();
        assert!(!p.complete, "problem exhausted before splitting");
        let mut probe = engine.clone();
        if let Some(sibling) = probe.split().unwrap() {
            // Acknowledge base checkpoint at seq = 1 (checkpoints = 1).
            sched
                .report(&cert, cp_report(&lease, 1, &engine, None))
                .unwrap();
            let (retained, _) = compute_rpc::encode_checkpoint(&probe).unwrap();
            engine = probe;
            break (retained, sibling);
        }
    };
    let p = engine.progress().unwrap();
    let split_rep = make_report(
        &lease,
        2,
        proto::ReportKind::Split,
        p.nodes,
        p.pruned,
        p.upper_bound,
        None,
        Some(retained),
        Some(sibling),
        None,
    );
    sched.report(&cert, split_rep.clone()).unwrap();
    sched.report(&cert, split_rep).unwrap();

    let ms = sched.metrics().unwrap();
    let js = ms.jobs.iter().find(|j| j.job_id == split_job).unwrap();
    let ss = sched.summary(&split_job).unwrap();
    assert_eq!(js.checkpoints, 2); // base checkpoint + split checkpoint (replay deduped)
    assert_eq!(js.queued, 1);
    assert_eq!(js.leased, 1);
    assert_eq!(js.nodes, ss.nodes);
    assert_eq!(js.pruned, ss.pruned);
    assert_eq!(js.upper_bound, ss.upper_bound);

    // Completed infeasible optimization job matches summary().
    let inf_job = unique("m-inf");
    let inf_problem = Problem {
        slots: 2,
        candidates: vec![
            Candidate {
                id: 1,
                fee_cents: Some(500),
                weekly_cents: Some(10),
                club_trained: Some(false),
                association_trained: Some(false),
                scores: vec![Some(50), Some(50)],
            },
            Candidate {
                id: 2,
                fee_cents: Some(500),
                weekly_cents: Some(10),
                club_trained: Some(false),
                association_trained: Some(false),
                scores: vec![Some(50), Some(50)],
            },
        ],
        fee_cap: 100,
        weekly_cap: 50,
        min_club: 0,
        min_association: 0,
    };
    sched.submit(&inf_job, "rev-inf", 20, &inf_problem).unwrap();
    let w2 = unique("w-m-inf");
    let c2 = peer_fp("cert-m-inf");
    let s2 = sched
        .register(&c2, reg_req(&w2, vec![proto::Operation::Optimization], 1))
        .unwrap()
        .session_id;
    let itask = unwrap_task(sched.acquire(&c2, acq_req(&w2, &s2, 1)).unwrap());
    let ilease = itask.lease.unwrap();
    let mut iengine = compute_rpc::decode_checkpoint(
        &inf_problem,
        itask.checkpoint.as_deref().unwrap(),
        &compute_rpc::sha256_hex(itask.checkpoint.as_deref().unwrap()),
    )
    .unwrap();
    solve_to_done(&mut iengine);
    sched
        .report(&c2, complete_report(&ilease, 1, &iengine, false))
        .unwrap();
    let mi = sched.metrics().unwrap();
    let ji = mi.jobs.iter().find(|j| j.job_id == inf_job).unwrap();
    let si = sched.summary(&inf_job).unwrap();
    assert_eq!(ji.status, "infeasible");
    assert_eq!(ji.status, si.status);
    assert_eq!(ji.incumbent_score, None);
    assert_eq!(ji.upper_bound, None);
    assert_eq!(ji.checkpoints, 1);

    // Cap returned jobs at 50 newest while keeping global queued count accurate.
    let srch_input = sample_search_input("rev-cap", 0, 2);
    for i in 0..55 {
        sched
            .submit_search(&unique(&format!("m-cap-{i}")), 0, &srch_input)
            .unwrap();
    }
    let mcap = sched.metrics().unwrap();
    assert_eq!(mcap.jobs.len(), 50);
    // 55 search jobs + 1 queued split sibling = 56 queued globally.
    assert_eq!(mcap.queued, 56);
    assert_eq!(mcap.leased, 1);
}
