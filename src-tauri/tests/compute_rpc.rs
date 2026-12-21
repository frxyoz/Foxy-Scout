#![cfg(feature = "cluster-rpc")]

use foxy_scout::compute_rpc::{
    self, proto, ChunkAssembler, MAX_CHUNK_BYTES, MAX_INPUT_BYTES, MAX_MESSAGE_BYTES,
    PROTOCOL_VERSION,
};
use foxy_scout::optimizer::{Candidate, Engine, Problem};
use foxy_scout::ranked_search::{self, Hit, Query, ShardResult};
use foxy_scout::scouting::{self, ScoutPlayer};
use std::collections::BTreeMap;
use tonic::Code;

fn sample_lease() -> proto::Lease {
    proto::Lease {
        job_id: "job-01".to_string(),
        task_id: "task-01".to_string(),
        generation: 3,
        session_id: "sess-abc".to_string(),
    }
}

fn sample_problem() -> Problem {
    Problem {
        slots: 2,
        candidates: vec![
            Candidate {
                id: 101,
                fee_cents: Some(1_000_000),
                weekly_cents: Some(50_000),
                club_trained: Some(true),
                association_trained: Some(true),
                scores: vec![Some(80), Some(70)],
            },
            Candidate {
                id: 102,
                fee_cents: Some(2_000_000),
                weekly_cents: Some(40_000),
                club_trained: Some(false),
                association_trained: Some(true),
                scores: vec![Some(75), Some(90)],
            },
            Candidate {
                id: 103,
                fee_cents: Some(1_500_000),
                weekly_cents: Some(30_000),
                club_trained: Some(true),
                association_trained: Some(false),
                scores: vec![Some(60), Some(85)],
            },
        ],
        fee_cap: 5_000_000,
        weekly_cap: 150_000,
        min_club: 1,
        min_association: 1,
    }
}

#[test]
fn register_heartbeat_acquire_report_roundtrip_and_validate() {
    let reg_req = proto::RegisterRequest {
        protocol_version: PROTOCOL_VERSION,
        worker_id: "worker-alpha.1".to_string(),
        capabilities: vec![
            proto::Operation::Optimization as i32,
            proto::Operation::Search as i32,
        ],
        capacity: 4,
        score_version: 1,
    };
    compute_rpc::validate_register_request(&reg_req).unwrap();
    let encoded = compute_rpc::encode_wire_message(&reg_req).unwrap();
    let decoded: proto::RegisterRequest = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, reg_req);

    let reg_resp = proto::RegisterResponse {
        protocol_version: PROTOCOL_VERSION,
        session_id: "sess-abc".to_string(),
        heartbeat_interval_ms: 5_000,
        accepted_capabilities: vec![proto::Operation::Optimization as i32],
    };
    compute_rpc::validate_register_response(&reg_resp).unwrap();
    let encoded = compute_rpc::encode_wire_message(&reg_resp).unwrap();
    let decoded: proto::RegisterResponse = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, reg_resp);

    let lease = sample_lease();
    let hb_req = proto::HeartbeatRequest {
        protocol_version: PROTOCOL_VERSION,
        session_id: lease.session_id.clone(),
        worker_id: "worker-alpha.1".to_string(),
        leases: vec![proto::LeaseStatus {
            lease: Some(lease.clone()),
            counters: Some(proto::Counters {
                nodes: 12,
                pruned: 4,
            }),
        }],
    };
    compute_rpc::validate_heartbeat_request(&hb_req).unwrap();
    let encoded = compute_rpc::encode_wire_message(&hb_req).unwrap();
    let decoded: proto::HeartbeatRequest = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, hb_req);

    let problem = sample_problem();
    let (_, input_ref) = compute_rpc::encode_problem(&problem).unwrap();
    let mut engine = Engine::new(&problem).unwrap();
    let progress = engine.advance(1).unwrap();
    let (ckpt_bytes, _) = compute_rpc::encode_checkpoint(&engine).unwrap();
    let incumbent_bytes = progress
        .best
        .as_ref()
        .map(|sol| compute_rpc::encode_solution(sol).unwrap().0);

    let hb_resp = proto::HeartbeatResponse {
        protocol_version: PROTOCOL_VERSION,
        heartbeat_interval_ms: 5_000,
        directives: vec![proto::LeaseDirective {
            lease: Some(lease.clone()),
            lease_ttl_ms: 30_000,
            cancel: false,
            split: true,
            incumbent: incumbent_bytes.clone(),
        }],
    };
    compute_rpc::validate_heartbeat_response(&hb_resp).unwrap();
    let encoded = compute_rpc::encode_wire_message(&hb_resp).unwrap();
    let decoded: proto::HeartbeatResponse = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, hb_resp);

    let acq_req = proto::AcquireRequest {
        protocol_version: PROTOCOL_VERSION,
        session_id: lease.session_id.clone(),
        worker_id: "worker-alpha.1".to_string(),
        available_capacity: 2,
    };
    compute_rpc::validate_acquire_request(&acq_req).unwrap();

    let acq_task = proto::AcquireResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: Some(proto::acquire_response::Outcome::Task(proto::Task {
            lease: Some(lease.clone()),
            lease_ttl_ms: 30_000,
            operation: proto::Operation::Optimization as i32,
            revision: "rev-0001".to_string(),
            score_version: 1,
            input: Some(input_ref),
            checkpoint: Some(ckpt_bytes.clone()),
            incumbent: incumbent_bytes.clone(),
        })),
    };
    compute_rpc::validate_acquire_response(&acq_task).unwrap();
    let encoded = compute_rpc::encode_wire_message(&acq_task).unwrap();
    let decoded: proto::AcquireResponse = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, acq_task);

    let acq_idle = proto::AcquireResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: Some(proto::acquire_response::Outcome::IdleBackoffMs(2_000)),
    };
    compute_rpc::validate_acquire_response(&acq_idle).unwrap();

    let report = proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease.clone()),
        report_seq: 1,
        kind: proto::ReportKind::Checkpoint as i32,
        counters: Some(proto::Counters {
            nodes: progress.nodes,
            pruned: progress.pruned,
        }),
        upper_bound: progress.upper_bound,
        incumbent: incumbent_bytes,
        checkpoint: Some(ckpt_bytes),
        sibling_frontier: None,
        search_result: None,
        error: None,
    };
    compute_rpc::validate_report_request(&report, None).unwrap();
    let encoded = compute_rpc::encode_wire_message(&report).unwrap();
    let decoded: proto::ReportRequest = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, report);

    let ack = proto::ReportResponse {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease),
        accepted_seq: 1,
        cancel: false,
    };
    compute_rpc::validate_report_response(&ack).unwrap();
    let encoded = compute_rpc::encode_wire_message(&ack).unwrap();
    let decoded: proto::ReportResponse = compute_rpc::decode_wire_message(&encoded).unwrap();
    assert_eq!(decoded, ack);
}

#[test]
fn typed_problem_solution_and_checkpoint_codec_roundtrip_and_tamper_rejection() {
    let problem = sample_problem();
    let (prob_bytes, input_ref) = compute_rpc::encode_problem(&problem).unwrap();
    let decoded_prob = compute_rpc::decode_problem(&prob_bytes, &input_ref.sha256_hex).unwrap();
    assert_eq!(decoded_prob, problem);

    // Tampered byte must be rejected before JSON decoding.
    let mut tampered = prob_bytes.clone();
    tampered[0] ^= 0x01;
    let err = compute_rpc::decode_problem(&tampered, &input_ref.sha256_hex).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    // Wrong payload codec version with matching digest must be rejected.
    let wrong_ver = serde_json::to_vec(&serde_json::json!({
        "version": 99,
        "payload": problem
    }))
    .unwrap();
    let wrong_ver_digest = compute_rpc::sha256_hex(&wrong_ver);
    let err = compute_rpc::decode_problem(&wrong_ver, &wrong_ver_digest).unwrap_err();
    assert_eq!(err.code, Code::Unimplemented);

    // Engine checkpoint roundtrip and continuation equivalence.
    let mut engine = Engine::new(&problem).unwrap();
    let p1 = engine.advance(1).unwrap();
    let sol = p1.best.clone().expect("greedy incumbent should exist");
    let (sol_bytes, sol_digest) = compute_rpc::encode_solution(&sol).unwrap();
    let decoded_sol = compute_rpc::decode_solution(&sol_bytes, &sol_digest).unwrap();
    assert_eq!(decoded_sol, sol);

    let (ckpt_bytes, ckpt_digest) = compute_rpc::encode_checkpoint(&engine).unwrap();
    let mut restored =
        compute_rpc::decode_checkpoint(&problem, &ckpt_bytes, &ckpt_digest).unwrap();
    let expected = engine.advance(1000).unwrap();
    let actual = restored.advance(1000).unwrap();
    assert_eq!(actual, expected);

    // Corrupt checkpoint digest is rejected.
    let mut bad_ckpt = ckpt_bytes.clone();
    let last = bad_ckpt.len() - 1;
    bad_ckpt[last] ^= 0xff;
    let err = compute_rpc::decode_checkpoint(&problem, &bad_ckpt, &ckpt_digest).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    // Foreign problem checkpoint is rejected even with matching transport digest.
    let mut foreign = problem.clone();
    foreign.fee_cap += 1;
    let err = compute_rpc::decode_checkpoint(&foreign, &ckpt_bytes, &ckpt_digest).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
}

#[test]
fn rejects_malformed_frames_bad_versions_unknown_enums_and_oversized_messages() {
    let err = compute_rpc::decode_wire_message::<proto::RegisterRequest>(&[0xff, 0xff, 0xff])
        .unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    let oversized = vec![0u8; MAX_MESSAGE_BYTES + 1];
    let err = compute_rpc::decode_wire_message::<proto::RegisterRequest>(&oversized).unwrap_err();
    assert_eq!(err.code, Code::ResourceExhausted);

    let bad_ver = proto::RegisterRequest {
        protocol_version: PROTOCOL_VERSION + 1,
        worker_id: "worker-1".to_string(),
        capabilities: vec![proto::Operation::Optimization as i32],
        capacity: 1,
        score_version: 1,
    };
    let err = compute_rpc::validate_register_request(&bad_ver).unwrap_err();
    assert_eq!(err.code, Code::Unimplemented);

    let unknown_op = proto::RegisterRequest {
        protocol_version: PROTOCOL_VERSION,
        worker_id: "worker-1".to_string(),
        capabilities: vec![99],
        capacity: 1,
        score_version: 1,
    };
    let err = compute_rpc::validate_register_request(&unknown_op).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    let unspec_op = proto::RegisterRequest {
        capabilities: vec![proto::Operation::Unspecified as i32],
        ..unknown_op
    };
    let err = compute_rpc::validate_register_request(&unspec_op).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    let dup_op = proto::RegisterRequest {
        capabilities: vec![
            proto::Operation::Search as i32,
            proto::Operation::Search as i32,
        ],
        ..unspec_op
    };
    let err = compute_rpc::validate_register_request(&dup_op).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    let bad_id = proto::RegisterRequest {
        worker_id: "bad worker/id".to_string(),
        capabilities: vec![proto::Operation::Search as i32],
        ..dup_op
    };
    let err = compute_rpc::validate_register_request(&bad_id).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    let oversized_input = proto::InputRef {
        sha256_hex: compute_rpc::sha256_hex(b"x"),
        length_bytes: MAX_INPUT_BYTES + 1,
    };
    let err = compute_rpc::validate_input_ref(&oversized_input).unwrap_err();
    assert_eq!(err.code, Code::ResourceExhausted);

    let huge_report = proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(sample_lease()),
        report_seq: 1,
        kind: proto::ReportKind::Checkpoint as i32,
        counters: Some(proto::Counters { nodes: 1, pruned: 0 }),
        upper_bound: None,
        incumbent: None,
        checkpoint: Some(vec![7u8; MAX_MESSAGE_BYTES + 1]),
        sibling_frontier: None,
        search_result: None,
        error: None,
    };
    let err = compute_rpc::validate_report_request(&huge_report, None).unwrap_err();
    assert_eq!(err.code, Code::ResourceExhausted);
    let err = compute_rpc::encode_wire_message(&huge_report).unwrap_err();
    assert_eq!(err.code, Code::ResourceExhausted);
}

#[test]
fn rejects_invalid_lease_and_report_combinations() {
    let lease = sample_lease();
    let mut wrong_gen = lease.clone();
    wrong_gen.generation = 2;
    let err = compute_rpc::validate_lease_match(&lease, &wrong_gen).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    let mut wrong_sess = lease.clone();
    wrong_sess.session_id = "other-sess".to_string();
    let err = compute_rpc::validate_lease_match(&lease, &wrong_sess).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    let mut zero_gen = lease.clone();
    zero_gen.generation = 0;
    let err = compute_rpc::validate_lease(&zero_gen).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    // Heartbeat lease session mismatch.
    let hb_mismatch = proto::HeartbeatRequest {
        protocol_version: PROTOCOL_VERSION,
        session_id: "sess-abc".to_string(),
        worker_id: "worker-1".to_string(),
        leases: vec![proto::LeaseStatus {
            lease: Some(wrong_sess),
            counters: Some(proto::Counters { nodes: 0, pruned: 0 }),
        }],
    };
    let err = compute_rpc::validate_heartbeat_request(&hb_mismatch).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    // Non-monotone report sequence.
    let ckpt_report = proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease.clone()),
        report_seq: 5,
        kind: proto::ReportKind::Checkpoint as i32,
        counters: Some(proto::Counters { nodes: 5, pruned: 1 }),
        upper_bound: Some(100),
        incumbent: None,
        checkpoint: Some(b"ckpt".to_vec()),
        sibling_frontier: None,
        search_result: None,
        error: None,
    };
    compute_rpc::validate_report_request(&ckpt_report, Some(4)).unwrap();
    let err = compute_rpc::validate_report_request(&ckpt_report, Some(5)).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);
    let err = compute_rpc::validate_report_request(&ckpt_report, Some(u64::MAX)).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    // Unknown report kind.
    let bad_kind = proto::ReportRequest {
        kind: 42,
        ..ckpt_report.clone()
    };
    assert_eq!(
        compute_rpc::validate_report_request(&bad_kind, None)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    // Split missing sibling frontier.
    let bad_split = proto::ReportRequest {
        kind: proto::ReportKind::Split as i32,
        sibling_frontier: None,
        ..ckpt_report.clone()
    };
    assert_eq!(
        compute_rpc::validate_report_request(&bad_split, None)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    // Improve missing incumbent.
    let bad_improve = proto::ReportRequest {
        kind: proto::ReportKind::Improve as i32,
        incumbent: None,
        ..ckpt_report.clone()
    };
    assert_eq!(
        compute_rpc::validate_report_request(&bad_improve, None)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    // Failure with payload bytes or missing error detail.
    let bad_failure_missing = proto::ReportRequest {
        kind: proto::ReportKind::Failure as i32,
        checkpoint: None,
        upper_bound: None,
        error: None,
        ..ckpt_report.clone()
    };
    assert_eq!(
        compute_rpc::validate_report_request(&bad_failure_missing, None)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    let bad_failure_extra = proto::ReportRequest {
        kind: proto::ReportKind::Failure as i32,
        checkpoint: Some(b"nope".to_vec()),
        upper_bound: None,
        error: Some(proto::ErrorDetail {
            code: "SOLVER_ERR".to_string(),
            message: "boom".to_string(),
        }),
        ..ckpt_report.clone()
    };
    assert_eq!(
        compute_rpc::validate_report_request(&bad_failure_extra, None)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    let valid_failure = proto::ReportRequest {
        kind: proto::ReportKind::Failure as i32,
        checkpoint: None,
        upper_bound: None,
        error: Some(proto::ErrorDetail {
            code: "SOLVER_ERR".to_string(),
            message: "boom".to_string(),
        }),
        ..ckpt_report.clone()
    };
    compute_rpc::validate_report_request(&valid_failure, None).unwrap();

    // Complete with both search_result and incumbent is invalid.
    let bad_complete = proto::ReportRequest {
        kind: proto::ReportKind::Complete as i32,
        checkpoint: None,
        incumbent: Some(b"sol".to_vec()),
        search_result: Some(b"hits".to_vec()),
        upper_bound: None,
        ..ckpt_report
    };
    assert_eq!(
        compute_rpc::validate_report_request(&bad_complete, None)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    // Valid infeasible optimization completion (no incumbent, no search result).
    let infeasible_complete = proto::ReportRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease),
        report_seq: 6,
        kind: proto::ReportKind::Complete as i32,
        counters: Some(proto::Counters { nodes: 9, pruned: 9 }),
        upper_bound: None,
        incumbent: None,
        checkpoint: None,
        sibling_frontier: None,
        search_result: None,
        error: None,
    };
    compute_rpc::validate_report_request(&infeasible_complete, Some(5)).unwrap();
}

#[test]
fn chunk_assembler_and_fetch_validation_handle_multi_chunk_and_corruption() {
    let payload: Vec<u8> = (0..(MAX_CHUNK_BYTES + 1234))
        .map(|i| (i % 251) as u8)
        .collect();
    let input = compute_rpc::input_ref_for_bytes(&payload).unwrap();
    let lease = sample_lease();

    let req0 = proto::FetchChunkRequest {
        protocol_version: PROTOCOL_VERSION,
        lease: Some(lease.clone()),
        sha256_hex: input.sha256_hex.clone(),
        offset: 0,
        max_bytes: MAX_CHUNK_BYTES as u32,
    };
    let resp0 = proto::FetchChunkResponse {
        protocol_version: PROTOCOL_VERSION,
        sha256_hex: input.sha256_hex.clone(),
        offset: 0,
        total_length: input.length_bytes,
        data: payload[..MAX_CHUNK_BYTES].to_vec(),
        eof: false,
    };
    compute_rpc::validate_fetch_chunk_response(&resp0, &req0).unwrap();

    let req1 = proto::FetchChunkRequest {
        offset: MAX_CHUNK_BYTES as u64,
        ..req0.clone()
    };
    let resp1 = proto::FetchChunkResponse {
        protocol_version: PROTOCOL_VERSION,
        sha256_hex: input.sha256_hex.clone(),
        offset: MAX_CHUNK_BYTES as u64,
        total_length: input.length_bytes,
        data: payload[MAX_CHUNK_BYTES..].to_vec(),
        eof: true,
    };
    compute_rpc::validate_fetch_chunk_response(&resp1, &req1).unwrap();

    // Valid multi-chunk assembly.
    let mut asm = ChunkAssembler::new(&input).unwrap();
    assert!(!asm.push(&resp0).unwrap());
    assert_eq!(asm.bytes_received(), MAX_CHUNK_BYTES as u64);
    assert!(!asm.is_complete());
    assert!(asm.push(&resp1).unwrap());
    assert!(asm.is_complete());
    assert_eq!(asm.finish().unwrap(), payload);

    // Reordered chunk rejected.
    let mut asm = ChunkAssembler::new(&input).unwrap();
    let err = asm.push(&resp1).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    // Truncated transfer rejected on finish and on premature EOF.
    let mut asm = ChunkAssembler::new(&input).unwrap();
    asm.push(&resp0).unwrap();
    let err = asm.finish().unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    let mut asm = ChunkAssembler::new(&input).unwrap();
    let premature_eof = proto::FetchChunkResponse {
        eof: true,
        ..resp0.clone()
    };
    let err = asm.push(&premature_eof).unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);

    // Corrupted final digest rejected and assembler refuses to release bytes.
    let mut asm = ChunkAssembler::new(&input).unwrap();
    asm.push(&resp0).unwrap();
    let mut corrupt_resp1 = resp1.clone();
    corrupt_resp1.data[0] ^= 0xaa;
    let err = asm.push(&corrupt_resp1).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);
    assert!(!asm.is_complete());
    assert_eq!(asm.finish().unwrap_err().code, Code::FailedPrecondition);

    // Oversized chunk request and response rejected.
    let oversized_req = proto::FetchChunkRequest {
        max_bytes: (MAX_CHUNK_BYTES + 1) as u32,
        ..req0.clone()
    };
    assert_eq!(
        compute_rpc::validate_fetch_chunk_request(&oversized_req)
            .unwrap_err()
            .code,
        Code::ResourceExhausted
    );

    let overflow_req = proto::FetchChunkRequest {
        offset: u64::MAX - 5,
        max_bytes: 16,
        ..req0.clone()
    };
    assert_eq!(
        compute_rpc::validate_fetch_chunk_request(&overflow_req)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    let oversized_resp = proto::FetchChunkResponse {
        data: vec![0u8; MAX_CHUNK_BYTES + 1],
        eof: false,
        ..resp0
    };
    assert_eq!(
        compute_rpc::validate_fetch_chunk_response(&oversized_resp, &req0)
            .unwrap_err()
            .code,
        Code::ResourceExhausted
    );
    let mut asm = ChunkAssembler::new(&input).unwrap();
    assert_eq!(
        asm.push(&oversized_resp).unwrap_err().code,
        Code::ResourceExhausted
    );

    // Roundtrip protobuf encoding of FetchChunk messages.
    let encoded_req = compute_rpc::encode_wire_message(&req0).unwrap();
    let decoded_req: proto::FetchChunkRequest =
        compute_rpc::decode_wire_message(&encoded_req).unwrap();
    assert_eq!(decoded_req, req0);

    let encoded_resp = compute_rpc::encode_wire_message(&resp1).unwrap();
    let decoded_resp: proto::FetchChunkResponse =
        compute_rpc::decode_wire_message(&encoded_resp).unwrap();
    assert_eq!(decoded_resp, resp1);
}

fn sample_scout_player(id: u64, age: u8, market_cents: u64, weekly_cents: u64, fin: u8) -> ScoutPlayer {
    let mut positions = BTreeMap::new();
    positions.insert("ST".to_string(), 18);
    let mut attributes = BTreeMap::new();
    attributes.insert("Fin".to_string(), fin);
    attributes.insert("Pac".to_string(), 15);
    ScoutPlayer {
        id,
        name: format!("Player {id}"),
        age: Some(age),
        market_cents: Some(market_cents),
        fee_cents: Some(market_cents),
        weekly_cents: Some(weekly_cents),
        positions,
        attributes,
        trained_clubs: None,
        trained_nations: None,
        save_local: None,
    }
}

fn sample_search_input() -> compute_rpc::SearchInput {
    let mut weights = BTreeMap::new();
    weights.insert("Fin".to_string(), 10);
    weights.insert("Pac".to_string(), 5);
    compute_rpc::SearchInput {
        query: Query {
            revision: "rev-search-1".to_string(),
            role: scouting::ScoreSpec {
                version: scouting::SCORE_SPEC_VERSION,
                position: "ST".to_string(),
                min_familiarity: 15,
                weights,
            },
            age_under: Some(26),
            market_under: Some(50_000_000),
            weekly_at_most: Some(100_000),
            usd_per_unit_micros: 1_000_000,
            k: 2,
        },
        shard: 0,
        players: vec![
            sample_scout_player(10, 22, 10_000_000, 40_000, 16),
            sample_scout_player(11, 24, 20_000_000, 50_000, 18),
            sample_scout_player(12, 21, 15_000_000, 30_000, 14),
        ],
    }
}

#[test]
fn search_input_and_result_codec_roundtrip_and_validate() {
    let input = sample_search_input();
    let (bytes, input_ref) = compute_rpc::encode_search_input(&input).unwrap();
    let decoded = compute_rpc::decode_search_input(&bytes, &input_ref.sha256_hex).unwrap();
    assert_eq!(decoded, input);

    // Digest check must happen before JSON decoding.
    let err = compute_rpc::decode_search_input(b"not-valid-json", &input_ref.sha256_hex).unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);

    // Wrong codec version with matching digest must be rejected.
    let wrong_ver = serde_json::to_vec(&serde_json::json!({
        "version": 99,
        "payload": input,
    }))
    .unwrap();
    let wrong_ver_digest = compute_rpc::sha256_hex(&wrong_ver);
    let err = compute_rpc::decode_search_input(&wrong_ver, &wrong_ver_digest).unwrap_err();
    assert_eq!(err.code, Code::Unimplemented);

    // Invalid revision, role, rate, shard >= 64, k == 0, k > 50_000 are rejected.
    let mut bad = input.clone();
    bad.query.revision = "bad rev".to_string();
    assert_eq!(
        compute_rpc::encode_search_input(&bad).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut bad = input.clone();
    bad.query.role.position = "INVALID".to_string();
    assert_eq!(
        compute_rpc::encode_search_input(&bad).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut bad = input.clone();
    bad.query.usd_per_unit_micros = 0;
    assert_eq!(
        compute_rpc::encode_search_input(&bad).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut bad = input.clone();
    bad.shard = 64;
    assert_eq!(
        compute_rpc::encode_search_input(&bad).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut bad = input.clone();
    bad.query.k = 0;
    assert_eq!(
        compute_rpc::encode_search_input(&bad).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut bad = input.clone();
    bad.query.k = 50_001;
    assert_eq!(
        compute_rpc::encode_search_input(&bad).unwrap_err().code,
        Code::InvalidArgument
    );

    // Wire cap allows k == 50_000.
    let mut max_k = input.clone();
    max_k.query.k = 50_000;
    let (max_k_bytes, max_k_ref) = compute_rpc::encode_search_input(&max_k).unwrap();
    assert_eq!(
        compute_rpc::decode_search_input(&max_k_bytes, &max_k_ref.sha256_hex)
            .unwrap()
            .query
            .k,
        50_000
    );

    // ShardResult codec roundtrip and validation.
    let shard_res = ranked_search::search_shard(&input.query, input.shard, &input.players).unwrap();
    let res_bytes = compute_rpc::encode_search_result(&shard_res).unwrap();
    let decoded_res = compute_rpc::decode_search_result(&res_bytes).unwrap();
    assert_eq!(decoded_res, shard_res);

    let mut bad_res = shard_res.clone();
    bad_res.shard = 64;
    assert_eq!(
        compute_rpc::encode_search_result(&bad_res).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut bad_res = shard_res.clone();
    bad_res.matched = bad_res.scanned + 1;
    assert_eq!(
        compute_rpc::encode_search_result(&bad_res).unwrap_err().code,
        Code::InvalidArgument
    );

    let mut unsorted = shard_res.clone();
    unsorted.hits.reverse();
    assert_eq!(
        compute_rpc::encode_search_result(&unsorted).unwrap_err().code,
        Code::InvalidArgument
    );

    let huge_hits: Vec<Hit> = (1..=50_001)
        .map(|i| Hit { id: i, score: 100 })
        .collect();
    let too_many = ShardResult {
        revision: "rev-search-1".to_string(),
        query_digest: shard_res.query_digest.clone(),
        shard: 0,
        hits: huge_hits,
        matched: 50_001,
        scanned: 50_001,
    };
    assert_eq!(
        compute_rpc::encode_search_result(&too_many).unwrap_err().code,
        Code::ResourceExhausted
    );

    let oversized_env = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "payload": shard_res,
        "pad": "x".repeat(MAX_MESSAGE_BYTES),
    }))
    .unwrap();
    assert_eq!(
        compute_rpc::decode_search_result(&oversized_env).unwrap_err().code,
        Code::ResourceExhausted
    );
}

#[test]
fn search_task_must_not_carry_checkpoint_or_incumbent() {
    let input = sample_search_input();
    let (_, input_ref) = compute_rpc::encode_search_input(&input).unwrap();
    let base_task = proto::Task {
        lease: Some(sample_lease()),
        lease_ttl_ms: 15_000,
        operation: proto::Operation::Search as i32,
        revision: "rev-search-1".to_string(),
        score_version: 1,
        input: Some(input_ref),
        checkpoint: None,
        incumbent: None,
    };
    let ok_resp = proto::AcquireResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: Some(proto::acquire_response::Outcome::Task(base_task.clone())),
    };
    compute_rpc::validate_acquire_response(&ok_resp).unwrap();

    let with_ckpt = proto::AcquireResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: Some(proto::acquire_response::Outcome::Task(proto::Task {
            checkpoint: Some(b"ckpt".to_vec()),
            ..base_task.clone()
        })),
    };
    assert_eq!(
        compute_rpc::validate_acquire_response(&with_ckpt)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );

    let with_inc = proto::AcquireResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: Some(proto::acquire_response::Outcome::Task(proto::Task {
            incumbent: Some(b"sol".to_vec()),
            ..base_task
        })),
    };
    assert_eq!(
        compute_rpc::validate_acquire_response(&with_inc)
            .unwrap_err()
            .code,
        Code::InvalidArgument
    );
}
