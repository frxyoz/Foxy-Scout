//! Versioned worker-to-coordinator gRPC protocol and typed payload codecs.
//!
//! Compiled only with the `cluster-rpc` feature (independent of
//! `cluster-store`). This module defines the generated `foxy.compute.v1`
//! protobuf types, protocol limits, structural validators, typed serde codecs
//! for [`Problem`], [`Solution`], and [`Engine`] checkpoints, and a streaming
//! [`ChunkAssembler`] with SHA-256 verification.
//!
//! No scheduler, mTLS server, or authentication logic lives here (those belong
//! to later stages).
//!
//! # Security and wire boundaries
//! - No raw Football Manager saves, SQL credentials, or executable payloads.
//! - Unknown protocol versions, unknown/unspecified enum values, oversized
//!   messages/chunks/inputs, malformed identifiers, mismatched digests, stale
//!   leases, and non-monotone report sequences are rejected.
//!
//! # gRPC status mapping
//! - [`Code::InvalidArgument`]: malformed frame/payload, invalid identifier or
//!   digest, unknown/unspecified enum value, bad chunk offset/length, or
//!   invalid report shape.
//! - [`Code::Unimplemented`]: unsupported `protocol_version`.
//! - [`Code::FailedPrecondition`]: mismatched lease/session, non-monotone
//!   `report_seq`, or digest/length mismatch.
//! - [`Code::ResourceExhausted`]: message, chunk, input, or collection cap
//!   exceeded.
//! - Later transport/scheduler stages additionally map `UNAUTHENTICATED`,
//!   `PERMISSION_DENIED`, `NOT_FOUND`, and `ABORTED`.

use crate::optimizer::{Engine, Problem, Solution};
use crate::ranked_search::{Query, ShardResult};
use crate::scouting::{self, ScoutPlayer};
use prost::Message;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use tonic::{Code, Status};

pub mod proto {
    tonic::include_proto!("foxy.compute.v1");
}

/// Wire protocol version understood by this build.
pub const PROTOCOL_VERSION: u32 = 1;
/// Version tag wrapped around serde-encoded [`Problem`] and [`Solution`] payloads.
pub const PAYLOAD_CODEC_VERSION: u16 = 1;
/// Maximum serialized protobuf message size on the wire (4 MiB).
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum payload bytes returned in a single `FetchChunk` response (1 MiB).
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
/// Maximum total length of a content-addressed input object (256 MiB).
pub const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum ASCII length of protocol identifiers.
pub const MAX_IDENTIFIER_LEN: usize = 128;
/// Maximum ASCII length of a worker failure code.
pub const MAX_ERROR_CODE_LEN: usize = 64;
/// Maximum UTF-8 byte length of a worker failure message.
pub const MAX_ERROR_MESSAGE_LEN: usize = 1024;
/// Maximum capability entries advertised or accepted in registration.
pub const MAX_CAPABILITIES: usize = 16;
/// Maximum active leases reported in a single heartbeat.
pub const MAX_HEARTBEAT_LEASES: usize = 256;
/// Maximum task capacity a worker may advertise or request.
pub const MAX_WORKER_CAPACITY: u32 = 1024;
/// Exclusive upper bound on valid search shard indices (`0..MAX_SEARCH_SHARDS`).
pub const MAX_SEARCH_SHARDS: u16 = 64;
/// Maximum top-`k` results permitted on the wire for ranked search tasks.
pub const MAX_SEARCH_K: usize = 50_000;
/// Minimum allowed heartbeat interval in milliseconds.
pub const MIN_HEARTBEAT_INTERVAL_MS: u64 = 100;
/// Maximum allowed heartbeat interval in milliseconds.
pub const MAX_HEARTBEAT_INTERVAL_MS: u64 = 300_000;
/// Minimum allowed lease TTL in milliseconds.
pub const MIN_LEASE_TTL_MS: u64 = 1_000;
/// Maximum allowed lease TTL in milliseconds.
pub const MAX_LEASE_TTL_MS: u64 = 3_600_000;
/// Maximum allowed idle backoff returned by `Acquire` in milliseconds.
pub const MAX_IDLE_BACKOFF_MS: u64 = 300_000;
/// Exact length of a lowercase hex-encoded SHA-256 digest.
pub const SHA256_HEX_LEN: usize = 64;

const INITIAL_CHUNK_CAPACITY: usize = 64 * 1024;

/// Structured protocol validation or codec error carrying its mapped gRPC code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolError {
    pub code: Code,
    pub message: String,
}

impl ProtocolError {
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self {
            code: Code::InvalidArgument,
            message: message.into(),
        }
    }

    pub fn unimplemented(message: impl Into<String>) -> Self {
        Self {
            code: Code::Unimplemented,
            message: message.into(),
        }
    }

    pub fn failed_precondition(message: impl Into<String>) -> Self {
        Self {
            code: Code::FailedPrecondition,
            message: message.into(),
        }
    }

    pub fn resource_exhausted(message: impl Into<String>) -> Self {
        Self {
            code: Code::ResourceExhausted,
            message: message.into(),
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ProtocolError {}

impl From<ProtocolError> for Status {
    fn from(error: ProtocolError) -> Self {
        Status::new(error.code, error.message)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionedEnvelope<T> {
    version: u16,
    payload: T,
}

#[derive(Deserialize)]
struct EnvelopeVersionOnly {
    version: u16,
}

/// Computes the lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Validates that `version` equals [`PROTOCOL_VERSION`].
pub fn validate_protocol_version(version: u32) -> Result<(), ProtocolError> {
    if version != PROTOCOL_VERSION {
        return Err(ProtocolError::unimplemented(format!(
            "unsupported protocol version {version}; expected {PROTOCOL_VERSION}"
        )));
    }
    Ok(())
}

/// Validates a bounded ASCII identifier (`[A-Za-z0-9._:-]`).
pub fn validate_identifier(name: &str, value: &str) -> Result<(), ProtocolError> {
    validate_bounded_token(name, value, MAX_IDENTIFIER_LEN)
}

fn validate_bounded_token(name: &str, value: &str, max_len: usize) -> Result<(), ProtocolError> {
    if value.is_empty() {
        return Err(ProtocolError::invalid_argument(format!(
            "{name} must not be empty"
        )));
    }
    if value.len() > max_len {
        return Err(ProtocolError::invalid_argument(format!(
            "{name} exceeds max length {max_len}"
        )));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(ProtocolError::invalid_argument(format!(
            "{name} contains invalid characters"
        )));
    }
    Ok(())
}

/// Validates a 64-character lowercase hex SHA-256 string.
pub fn validate_sha256_hex(hex: &str) -> Result<(), ProtocolError> {
    if hex.len() != SHA256_HEX_LEN {
        return Err(ProtocolError::invalid_argument(format!(
            "sha256 digest must be {SHA256_HEX_LEN} lowercase hex characters"
        )));
    }
    if !hex
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ProtocolError::invalid_argument(
            "sha256 digest must contain only lowercase hexadecimal characters",
        ));
    }
    Ok(())
}

/// Verifies `bytes` against an exact lowercase SHA-256 hex digest.
pub fn verify_digest(bytes: &[u8], expected_sha256: &str) -> Result<(), ProtocolError> {
    validate_sha256_hex(expected_sha256)?;
    let actual = sha256_hex(bytes);
    if actual != expected_sha256 {
        return Err(ProtocolError::failed_precondition(format!(
            "digest mismatch: expected {expected_sha256}, got {actual}"
        )));
    }
    Ok(())
}

/// Validates a raw protobuf `Operation` discriminant.
pub fn validate_operation(raw: i32) -> Result<proto::Operation, ProtocolError> {
    match proto::Operation::try_from(raw) {
        Ok(op) if op != proto::Operation::Unspecified => Ok(op),
        Ok(_) => Err(ProtocolError::invalid_argument(
            "operation must not be OPERATION_UNSPECIFIED",
        )),
        Err(_) => Err(ProtocolError::invalid_argument(format!(
            "unknown operation enum value {raw}"
        ))),
    }
}

/// Validates a raw protobuf `ReportKind` discriminant.
pub fn validate_report_kind(raw: i32) -> Result<proto::ReportKind, ProtocolError> {
    match proto::ReportKind::try_from(raw) {
        Ok(kind) if kind != proto::ReportKind::Unspecified => Ok(kind),
        Ok(_) => Err(ProtocolError::invalid_argument(
            "report kind must not be REPORT_KIND_UNSPECIFIED",
        )),
        Err(_) => Err(ProtocolError::invalid_argument(format!(
            "unknown report kind enum value {raw}"
        ))),
    }
}

/// Validates that a serialized wire message length is within [`MAX_MESSAGE_BYTES`].
pub fn validate_message_len(len: usize) -> Result<(), ProtocolError> {
    if len > MAX_MESSAGE_BYTES {
        return Err(ProtocolError::resource_exhausted(format!(
            "wire message size {len} exceeds max {MAX_MESSAGE_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Validates that `msg`'s protobuf-encoded length is within [`MAX_MESSAGE_BYTES`].
pub fn validate_encoded_message<M: Message>(msg: &M) -> Result<usize, ProtocolError> {
    let len = msg.encoded_len();
    validate_message_len(len)?;
    Ok(len)
}

/// Encodes a protobuf message after enforcing [`MAX_MESSAGE_BYTES`].
pub fn encode_wire_message<M: Message>(msg: &M) -> Result<Vec<u8>, ProtocolError> {
    let len = validate_encoded_message(msg)?;
    let mut buf = Vec::with_capacity(len);
    msg.encode(&mut buf)
        .map_err(|err| ProtocolError::invalid_argument(format!("encode failed: {err}")))?;
    Ok(buf)
}

/// Decodes a protobuf message after enforcing [`MAX_MESSAGE_BYTES`].
pub fn decode_wire_message<M: Message + Default>(bytes: &[u8]) -> Result<M, ProtocolError> {
    validate_message_len(bytes.len())?;
    M::decode(bytes)
        .map_err(|err| ProtocolError::invalid_argument(format!("malformed protobuf frame: {err}")))
}

/// Validates a content-addressed [`proto::InputRef`].
pub fn validate_input_ref(input: &proto::InputRef) -> Result<(), ProtocolError> {
    validate_sha256_hex(&input.sha256_hex)?;
    if input.length_bytes == 0 {
        return Err(ProtocolError::invalid_argument(
            "input length_bytes must be greater than zero",
        ));
    }
    if input.length_bytes > MAX_INPUT_BYTES {
        return Err(ProtocolError::resource_exhausted(format!(
            "input length_bytes {} exceeds max {MAX_INPUT_BYTES}",
            input.length_bytes
        )));
    }
    Ok(())
}

/// Builds a validated [`proto::InputRef`] for raw input bytes.
pub fn input_ref_for_bytes(bytes: &[u8]) -> Result<proto::InputRef, ProtocolError> {
    let length_bytes = u64::try_from(bytes.len())
        .map_err(|_| ProtocolError::resource_exhausted("input length overflows u64"))?;
    let input = proto::InputRef {
        sha256_hex: sha256_hex(bytes),
        length_bytes,
    };
    validate_input_ref(&input)?;
    Ok(input)
}

fn validate_capabilities(capabilities: &[i32], field: &str) -> Result<(), ProtocolError> {
    if capabilities.is_empty() {
        return Err(ProtocolError::invalid_argument(format!(
            "{field} must not be empty"
        )));
    }
    if capabilities.len() > MAX_CAPABILITIES {
        return Err(ProtocolError::resource_exhausted(format!(
            "{field} length {} exceeds max {MAX_CAPABILITIES}",
            capabilities.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for &raw in capabilities {
        let op = validate_operation(raw)?;
        if !seen.insert(op as i32) {
            return Err(ProtocolError::invalid_argument(format!(
                "{field} contains duplicate operation {}",
                op as i32
            )));
        }
    }
    Ok(())
}

fn validate_interval(name: &str, value: u64, min: u64, max: u64) -> Result<(), ProtocolError> {
    if value < min || value > max {
        return Err(ProtocolError::invalid_argument(format!(
            "{name} {value} must be in [{min}, {max}]"
        )));
    }
    Ok(())
}

fn validate_optional_blob(name: &str, blob: Option<&Vec<u8>>) -> Result<(), ProtocolError> {
    if let Some(bytes) = blob {
        if bytes.is_empty() {
            return Err(ProtocolError::invalid_argument(format!(
                "{name} must not be empty when present"
            )));
        }
        validate_message_len(bytes.len())?;
    }
    Ok(())
}

fn require_blob<'a>(name: &str, blob: Option<&'a Vec<u8>>) -> Result<&'a [u8], ProtocolError> {
    match blob {
        Some(bytes) if !bytes.is_empty() => {
            validate_message_len(bytes.len())?;
            Ok(bytes.as_slice())
        }
        _ => Err(ProtocolError::invalid_argument(format!(
            "{name} must be present and non-empty"
        ))),
    }
}

fn forbid_blob(name: &str, blob: Option<&Vec<u8>>) -> Result<(), ProtocolError> {
    if blob.is_some() {
        return Err(ProtocolError::invalid_argument(format!(
            "{name} is not permitted for this report kind"
        )));
    }
    Ok(())
}

/// Validates a lease identity.
pub fn validate_lease(lease: &proto::Lease) -> Result<(), ProtocolError> {
    validate_identifier("lease.job_id", &lease.job_id)?;
    validate_identifier("lease.task_id", &lease.task_id)?;
    validate_identifier("lease.session_id", &lease.session_id)?;
    if lease.generation == 0 {
        return Err(ProtocolError::invalid_argument(
            "lease.generation must be >= 1",
        ));
    }
    Ok(())
}

/// Validates both leases and asserts exact job, task, generation, and session
/// equality.
pub fn validate_lease_match(
    expected: &proto::Lease,
    actual: &proto::Lease,
) -> Result<(), ProtocolError> {
    validate_lease(expected)?;
    validate_lease(actual)?;
    if expected.session_id != actual.session_id {
        return Err(ProtocolError::failed_precondition(
            "lease session_id does not match active session",
        ));
    }
    if expected.job_id != actual.job_id || expected.task_id != actual.task_id {
        return Err(ProtocolError::failed_precondition(
            "lease job_id/task_id does not match expected lease",
        ));
    }
    if expected.generation != actual.generation {
        return Err(ProtocolError::failed_precondition(format!(
            "stale lease generation: expected {}, got {}",
            expected.generation, actual.generation
        )));
    }
    Ok(())
}

/// Validates a worker registration request.
pub fn validate_register_request(req: &proto::RegisterRequest) -> Result<(), ProtocolError> {
    validate_protocol_version(req.protocol_version)?;
    validate_identifier("worker_id", &req.worker_id)?;
    validate_capabilities(&req.capabilities, "capabilities")?;
    if req.capacity == 0 || req.capacity > MAX_WORKER_CAPACITY {
        return Err(ProtocolError::invalid_argument(format!(
            "capacity {} must be in [1, {MAX_WORKER_CAPACITY}]",
            req.capacity
        )));
    }
    if req.score_version == 0 {
        return Err(ProtocolError::invalid_argument(
            "score_version must be >= 1",
        ));
    }
    validate_encoded_message(req)?;
    Ok(())
}

/// Validates a coordinator registration response.
pub fn validate_register_response(resp: &proto::RegisterResponse) -> Result<(), ProtocolError> {
    validate_protocol_version(resp.protocol_version)?;
    validate_identifier("session_id", &resp.session_id)?;
    validate_interval(
        "heartbeat_interval_ms",
        resp.heartbeat_interval_ms,
        MIN_HEARTBEAT_INTERVAL_MS,
        MAX_HEARTBEAT_INTERVAL_MS,
    )?;
    validate_capabilities(&resp.accepted_capabilities, "accepted_capabilities")?;
    validate_encoded_message(resp)?;
    Ok(())
}

/// Validates a worker heartbeat request.
pub fn validate_heartbeat_request(req: &proto::HeartbeatRequest) -> Result<(), ProtocolError> {
    validate_protocol_version(req.protocol_version)?;
    validate_identifier("session_id", &req.session_id)?;
    validate_identifier("worker_id", &req.worker_id)?;
    if req.leases.len() > MAX_HEARTBEAT_LEASES {
        return Err(ProtocolError::resource_exhausted(format!(
            "heartbeat leases count {} exceeds max {MAX_HEARTBEAT_LEASES}",
            req.leases.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for status in &req.leases {
        let lease = status
            .lease
            .as_ref()
            .ok_or_else(|| ProtocolError::invalid_argument("heartbeat lease status missing lease"))?;
        validate_lease(lease)?;
        if lease.session_id != req.session_id {
            return Err(ProtocolError::failed_precondition(
                "heartbeat lease session_id does not match request session_id",
            ));
        }
        if status.counters.is_none() {
            return Err(ProtocolError::invalid_argument(
                "heartbeat lease status missing counters",
            ));
        }
        if !seen.insert((lease.job_id.as_str(), lease.task_id.as_str())) {
            return Err(ProtocolError::invalid_argument(format!(
                "duplicate lease ({}, {}) in heartbeat",
                lease.job_id, lease.task_id
            )));
        }
    }
    validate_encoded_message(req)?;
    Ok(())
}

/// Validates a coordinator heartbeat response.
pub fn validate_heartbeat_response(resp: &proto::HeartbeatResponse) -> Result<(), ProtocolError> {
    validate_protocol_version(resp.protocol_version)?;
    validate_interval(
        "heartbeat_interval_ms",
        resp.heartbeat_interval_ms,
        MIN_HEARTBEAT_INTERVAL_MS,
        MAX_HEARTBEAT_INTERVAL_MS,
    )?;
    if resp.directives.len() > MAX_HEARTBEAT_LEASES {
        return Err(ProtocolError::resource_exhausted(format!(
            "heartbeat directives count {} exceeds max {MAX_HEARTBEAT_LEASES}",
            resp.directives.len()
        )));
    }
    let mut seen = BTreeSet::new();
    for directive in &resp.directives {
        let lease = directive.lease.as_ref().ok_or_else(|| {
            ProtocolError::invalid_argument("heartbeat directive missing lease")
        })?;
        validate_lease(lease)?;
        validate_interval(
            "lease_ttl_ms",
            directive.lease_ttl_ms,
            MIN_LEASE_TTL_MS,
            MAX_LEASE_TTL_MS,
        )?;
        validate_optional_blob("directive.incumbent", directive.incumbent.as_ref())?;
        if !seen.insert((lease.job_id.as_str(), lease.task_id.as_str())) {
            return Err(ProtocolError::invalid_argument(format!(
                "duplicate directive for lease ({}, {})",
                lease.job_id, lease.task_id
            )));
        }
    }
    validate_encoded_message(resp)?;
    Ok(())
}

/// Validates a worker task acquisition request.
pub fn validate_acquire_request(req: &proto::AcquireRequest) -> Result<(), ProtocolError> {
    validate_protocol_version(req.protocol_version)?;
    validate_identifier("session_id", &req.session_id)?;
    validate_identifier("worker_id", &req.worker_id)?;
    if req.available_capacity == 0 || req.available_capacity > MAX_WORKER_CAPACITY {
        return Err(ProtocolError::invalid_argument(format!(
            "available_capacity {} must be in [1, {MAX_WORKER_CAPACITY}]",
            req.available_capacity
        )));
    }
    validate_encoded_message(req)?;
    Ok(())
}

/// Validates a coordinator task acquisition response.
pub fn validate_acquire_response(resp: &proto::AcquireResponse) -> Result<(), ProtocolError> {
    validate_protocol_version(resp.protocol_version)?;
    match resp.outcome.as_ref() {
        Some(proto::acquire_response::Outcome::Task(task)) => {
            let lease = task
                .lease
                .as_ref()
                .ok_or_else(|| ProtocolError::invalid_argument("task missing lease"))?;
            validate_lease(lease)?;
            validate_interval(
                "lease_ttl_ms",
                task.lease_ttl_ms,
                MIN_LEASE_TTL_MS,
                MAX_LEASE_TTL_MS,
            )?;
            let op = validate_operation(task.operation)?;
            validate_identifier("task.revision", &task.revision)?;
            if task.score_version == 0 {
                return Err(ProtocolError::invalid_argument(
                    "task.score_version must be >= 1",
                ));
            }
            let input = task
                .input
                .as_ref()
                .ok_or_else(|| ProtocolError::invalid_argument("task missing input reference"))?;
            validate_input_ref(input)?;
            if op == proto::Operation::Search {
                forbid_blob("task.checkpoint", task.checkpoint.as_ref())?;
                forbid_blob("task.incumbent", task.incumbent.as_ref())?;
            } else {
                validate_optional_blob("task.checkpoint", task.checkpoint.as_ref())?;
                validate_optional_blob("task.incumbent", task.incumbent.as_ref())?;
            }
        }
        Some(proto::acquire_response::Outcome::IdleBackoffMs(backoff)) => {
            validate_interval("idle_backoff_ms", *backoff, 1, MAX_IDLE_BACKOFF_MS)?;
        }
        None => {
            return Err(ProtocolError::invalid_argument(
                "acquire response missing outcome",
            ));
        }
    }
    validate_encoded_message(resp)?;
    Ok(())
}

/// Validates a worker failure error payload.
pub fn validate_error_detail(err: &proto::ErrorDetail) -> Result<(), ProtocolError> {
    validate_bounded_token("error.code", &err.code, MAX_ERROR_CODE_LEN)?;
    if err.message.trim().is_empty() {
        return Err(ProtocolError::invalid_argument(
            "error.message must not be empty",
        ));
    }
    if err.message.len() > MAX_ERROR_MESSAGE_LEN {
        return Err(ProtocolError::invalid_argument(format!(
            "error.message exceeds max length {MAX_ERROR_MESSAGE_LEN}"
        )));
    }
    Ok(())
}

/// Validates a worker progress/terminal report and sequence monotonicity.
///
/// When `last_accepted_seq` is `Some(prev)`, `req.report_seq` must be strictly
/// greater than `prev`.
pub fn validate_report_request(
    req: &proto::ReportRequest,
    last_accepted_seq: Option<u64>,
) -> Result<(), ProtocolError> {
    validate_protocol_version(req.protocol_version)?;
    let lease = req
        .lease
        .as_ref()
        .ok_or_else(|| ProtocolError::invalid_argument("report missing lease"))?;
    validate_lease(lease)?;
    if req.report_seq == 0 {
        return Err(ProtocolError::invalid_argument(
            "report_seq must be >= 1",
        ));
    }
    if let Some(prev) = last_accepted_seq {
        if prev == u64::MAX {
            return Err(ProtocolError::failed_precondition(
                "report sequence space exhausted",
            ));
        }
        if req.report_seq <= prev {
            return Err(ProtocolError::failed_precondition(format!(
                "non-monotone report_seq: got {}, last accepted was {prev}",
                req.report_seq
            )));
        }
    }
    if req.counters.is_none() {
        return Err(ProtocolError::invalid_argument("report missing counters"));
    }

    let kind = validate_report_kind(req.kind)?;
    match kind {
        proto::ReportKind::Unspecified => unreachable!("validated above"),
        proto::ReportKind::Checkpoint => {
            require_blob("checkpoint", req.checkpoint.as_ref())?;
            validate_optional_blob("incumbent", req.incumbent.as_ref())?;
            forbid_blob("sibling_frontier", req.sibling_frontier.as_ref())?;
            forbid_blob("search_result", req.search_result.as_ref())?;
            if req.error.is_some() {
                return Err(ProtocolError::invalid_argument(
                    "error is not permitted for REPORT_KIND_CHECKPOINT",
                ));
            }
        }
        proto::ReportKind::Improve => {
            require_blob("incumbent", req.incumbent.as_ref())?;
            validate_optional_blob("checkpoint", req.checkpoint.as_ref())?;
            forbid_blob("sibling_frontier", req.sibling_frontier.as_ref())?;
            forbid_blob("search_result", req.search_result.as_ref())?;
            if req.error.is_some() {
                return Err(ProtocolError::invalid_argument(
                    "error is not permitted for REPORT_KIND_IMPROVE",
                ));
            }
        }
        proto::ReportKind::Split => {
            require_blob("checkpoint", req.checkpoint.as_ref())?;
            require_blob("sibling_frontier", req.sibling_frontier.as_ref())?;
            validate_optional_blob("incumbent", req.incumbent.as_ref())?;
            forbid_blob("search_result", req.search_result.as_ref())?;
            if req.error.is_some() {
                return Err(ProtocolError::invalid_argument(
                    "error is not permitted for REPORT_KIND_SPLIT",
                ));
            }
        }
        proto::ReportKind::Complete => {
            forbid_blob("sibling_frontier", req.sibling_frontier.as_ref())?;
            if req.error.is_some() {
                return Err(ProtocolError::invalid_argument(
                    "error is not permitted for REPORT_KIND_COMPLETE",
                ));
            }
            if req.search_result.is_some() {
                require_blob("search_result", req.search_result.as_ref())?;
                forbid_blob("incumbent", req.incumbent.as_ref())?;
                forbid_blob("checkpoint", req.checkpoint.as_ref())?;
                if req.upper_bound.is_some() {
                    return Err(ProtocolError::invalid_argument(
                        "upper_bound is not permitted with search_result",
                    ));
                }
            } else {
                validate_optional_blob("incumbent", req.incumbent.as_ref())?;
                validate_optional_blob("checkpoint", req.checkpoint.as_ref())?;
            }
        }
        proto::ReportKind::Failure => {
            let err = req.error.as_ref().ok_or_else(|| {
                ProtocolError::invalid_argument("REPORT_KIND_FAILURE requires error detail")
            })?;
            validate_error_detail(err)?;
            forbid_blob("incumbent", req.incumbent.as_ref())?;
            forbid_blob("checkpoint", req.checkpoint.as_ref())?;
            forbid_blob("sibling_frontier", req.sibling_frontier.as_ref())?;
            forbid_blob("search_result", req.search_result.as_ref())?;
            if req.upper_bound.is_some() {
                return Err(ProtocolError::invalid_argument(
                    "upper_bound is not permitted for REPORT_KIND_FAILURE",
                ));
            }
        }
    }

    validate_encoded_message(req)?;
    Ok(())
}

/// Validates a coordinator report acknowledgement.
pub fn validate_report_response(resp: &proto::ReportResponse) -> Result<(), ProtocolError> {
    validate_protocol_version(resp.protocol_version)?;
    let lease = resp
        .lease
        .as_ref()
        .ok_or_else(|| ProtocolError::invalid_argument("report response missing lease"))?;
    validate_lease(lease)?;
    if resp.accepted_seq == 0 {
        return Err(ProtocolError::invalid_argument(
            "accepted_seq must be >= 1",
        ));
    }
    validate_encoded_message(resp)?;
    Ok(())
}

/// Validates a worker `FetchChunk` request.
pub fn validate_fetch_chunk_request(req: &proto::FetchChunkRequest) -> Result<(), ProtocolError> {
    validate_protocol_version(req.protocol_version)?;
    let lease = req
        .lease
        .as_ref()
        .ok_or_else(|| ProtocolError::invalid_argument("fetch chunk request missing lease"))?;
    validate_lease(lease)?;
    validate_sha256_hex(&req.sha256_hex)?;
    if req.max_bytes == 0 {
        return Err(ProtocolError::invalid_argument(
            "max_bytes must be greater than zero",
        ));
    }
    if usize::try_from(req.max_bytes)
        .map(|n| n > MAX_CHUNK_BYTES)
        .unwrap_or(true)
    {
        return Err(ProtocolError::resource_exhausted(format!(
            "max_bytes {} exceeds chunk limit {MAX_CHUNK_BYTES}",
            req.max_bytes
        )));
    }
    if req.offset >= MAX_INPUT_BYTES {
        return Err(ProtocolError::invalid_argument(format!(
            "offset {} exceeds max input size {MAX_INPUT_BYTES}",
            req.offset
        )));
    }
    if req.offset.checked_add(u64::from(req.max_bytes)).is_none() {
        return Err(ProtocolError::invalid_argument(
            "chunk offset + max_bytes overflows u64",
        ));
    }
    validate_encoded_message(req)?;
    Ok(())
}

/// Validates a coordinator `FetchChunk` response against its originating request.
pub fn validate_fetch_chunk_response(
    resp: &proto::FetchChunkResponse,
    req: &proto::FetchChunkRequest,
) -> Result<(), ProtocolError> {
    validate_fetch_chunk_request(req)?;
    validate_protocol_version(resp.protocol_version)?;
    validate_sha256_hex(&resp.sha256_hex)?;
    if resp.sha256_hex != req.sha256_hex {
        return Err(ProtocolError::failed_precondition(
            "chunk response digest does not match request",
        ));
    }
    if resp.total_length == 0 {
        return Err(ProtocolError::invalid_argument(
            "chunk total_length must be greater than zero",
        ));
    }
    if resp.total_length > MAX_INPUT_BYTES {
        return Err(ProtocolError::resource_exhausted(format!(
            "chunk total_length {} exceeds max {MAX_INPUT_BYTES}",
            resp.total_length
        )));
    }
    if resp.offset != req.offset {
        return Err(ProtocolError::failed_precondition(format!(
            "chunk offset mismatch: expected {}, got {}",
            req.offset, resp.offset
        )));
    }
    if req.offset >= resp.total_length {
        return Err(ProtocolError::invalid_argument(
            "chunk offset is at or beyond total_length",
        ));
    }
    if resp.data.len() > MAX_CHUNK_BYTES {
        return Err(ProtocolError::resource_exhausted(format!(
            "chunk data length {} exceeds max {MAX_CHUNK_BYTES}",
            resp.data.len()
        )));
    }
    if resp.data.len() > req.max_bytes as usize {
        return Err(ProtocolError::invalid_argument(format!(
            "chunk data length {} exceeds requested max_bytes {}",
            resp.data.len(),
            req.max_bytes
        )));
    }
    let chunk_len = u64::try_from(resp.data.len())
        .map_err(|_| ProtocolError::invalid_argument("chunk length overflows u64"))?;
    let end = resp
        .offset
        .checked_add(chunk_len)
        .ok_or_else(|| ProtocolError::invalid_argument("chunk end offset overflows u64"))?;
    if end > resp.total_length {
        return Err(ProtocolError::invalid_argument(
            "chunk exceeds declared total_length",
        ));
    }
    if resp.eof {
        if end != resp.total_length {
            return Err(ProtocolError::invalid_argument(
                "eof chunk does not reach total_length",
            ));
        }
    } else if resp.data.is_empty() || end >= resp.total_length {
        return Err(ProtocolError::invalid_argument(
            "non-eof chunk must be non-empty and end before total_length",
        ));
    }
    validate_encoded_message(resp)?;
    Ok(())
}

fn encode_versioned<T: Serialize>(value: &T, max_bytes: u64) -> Result<(Vec<u8>, String), ProtocolError> {
    let envelope = VersionedEnvelope {
        version: PAYLOAD_CODEC_VERSION,
        payload: value,
    };
    let bytes = serde_json::to_vec(&envelope).map_err(|err| {
        ProtocolError::invalid_argument(format!("cannot serialize payload: {err}"))
    })?;
    let len = u64::try_from(bytes.len())
        .map_err(|_| ProtocolError::resource_exhausted("payload length overflows u64"))?;
    if len == 0 || len > max_bytes {
        return Err(ProtocolError::resource_exhausted(format!(
            "encoded payload size {len} exceeds limit {max_bytes}"
        )));
    }
    let digest = sha256_hex(&bytes);
    Ok((bytes, digest))
}

fn decode_versioned_envelope<T: DeserializeOwned>(
    bytes: &[u8],
    max_bytes: u64,
) -> Result<T, ProtocolError> {
    let len = u64::try_from(bytes.len())
        .map_err(|_| ProtocolError::resource_exhausted("payload length overflows u64"))?;
    if len == 0 {
        return Err(ProtocolError::invalid_argument("payload must not be empty"));
    }
    if len > max_bytes {
        return Err(ProtocolError::resource_exhausted(format!(
            "payload size {len} exceeds limit {max_bytes}"
        )));
    }
    let header: EnvelopeVersionOnly = serde_json::from_slice(bytes).map_err(|err| {
        ProtocolError::invalid_argument(format!("malformed versioned payload envelope: {err}"))
    })?;
    if header.version != PAYLOAD_CODEC_VERSION {
        return Err(ProtocolError::unimplemented(format!(
            "unsupported payload codec version {}; expected {PAYLOAD_CODEC_VERSION}",
            header.version
        )));
    }
    let envelope: VersionedEnvelope<T> = serde_json::from_slice(bytes).map_err(|err| {
        ProtocolError::invalid_argument(format!("malformed payload body: {err}"))
    })?;
    Ok(envelope.payload)
}

fn decode_versioned<T: DeserializeOwned>(
    bytes: &[u8],
    expected_sha256: &str,
    max_bytes: u64,
) -> Result<T, ProtocolError> {
    let len = u64::try_from(bytes.len())
        .map_err(|_| ProtocolError::resource_exhausted("payload length overflows u64"))?;
    if len == 0 {
        return Err(ProtocolError::invalid_argument("payload must not be empty"));
    }
    if len > max_bytes {
        return Err(ProtocolError::resource_exhausted(format!(
            "payload size {len} exceeds limit {max_bytes}"
        )));
    }
    // Always verify the exact content digest before parsing JSON.
    verify_digest(bytes, expected_sha256)?;
    decode_versioned_envelope(bytes, max_bytes)
}

/// Content-addressed input payload for one distributed ranked-search shard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchInput {
    pub query: Query,
    pub shard: u16,
    pub players: Vec<ScoutPlayer>,
}

fn validate_search_input(input: &SearchInput) -> Result<(), ProtocolError> {
    validate_identifier("query.revision", &input.query.revision)?;
    scouting::validate_spec(&input.query.role).map_err(ProtocolError::invalid_argument)?;
    if input.query.usd_per_unit_micros == 0 {
        return Err(ProtocolError::invalid_argument(
            "usd_per_unit_micros must be greater than zero",
        ));
    }
    if input.shard >= MAX_SEARCH_SHARDS {
        return Err(ProtocolError::invalid_argument(format!(
            "search shard {} must be < {MAX_SEARCH_SHARDS}",
            input.shard
        )));
    }
    if input.query.k == 0 || input.query.k > MAX_SEARCH_K {
        return Err(ProtocolError::invalid_argument(format!(
            "search k {} must be in [1, {MAX_SEARCH_K}]",
            input.query.k
        )));
    }
    Ok(())
}

fn validate_search_result(result: &ShardResult) -> Result<(), ProtocolError> {
    validate_identifier("search_result.revision", &result.revision)?;
    validate_sha256_hex(&result.query_digest)?;
    if result.shard >= MAX_SEARCH_SHARDS {
        return Err(ProtocolError::invalid_argument(format!(
            "search shard {} must be < {MAX_SEARCH_SHARDS}",
            result.shard
        )));
    }
    if result.hits.len() > MAX_SEARCH_K {
        return Err(ProtocolError::resource_exhausted(format!(
            "search result hit count {} exceeds max {MAX_SEARCH_K}",
            result.hits.len()
        )));
    }
    if result.matched > result.scanned {
        return Err(ProtocolError::invalid_argument(format!(
            "search result matched ({}) exceeds scanned ({})",
            result.matched, result.scanned
        )));
    }
    let hits_len = u64::try_from(result.hits.len())
        .map_err(|_| ProtocolError::resource_exhausted("search result hit count overflows u64"))?;
    if hits_len > result.matched {
        return Err(ProtocolError::invalid_argument(format!(
            "search result hit count ({hits_len}) exceeds matched ({})",
            result.matched
        )));
    }
    let mut seen_ids = BTreeSet::new();
    let mut prev: Option<(i32, u64)> = None;
    for hit in &result.hits {
        if hit.id == 0 {
            return Err(ProtocolError::invalid_argument(
                "search result contains zero hit id",
            ));
        }
        if !seen_ids.insert(hit.id) {
            return Err(ProtocolError::invalid_argument(format!(
                "search result contains duplicate hit id {}",
                hit.id
            )));
        }
        if let Some((prev_score, prev_id)) = prev {
            let ord = hit.score.cmp(&prev_score).then_with(|| prev_id.cmp(&hit.id));
            if ord == std::cmp::Ordering::Greater || ord == std::cmp::Ordering::Equal {
                return Err(ProtocolError::invalid_argument(
                    "search result hits are not strictly ordered",
                ));
            }
        }
        prev = Some((hit.score, hit.id));
    }
    Ok(())
}

/// Encodes a [`SearchInput`] into a versioned bounded JSON envelope and its [`proto::InputRef`].
pub fn encode_search_input(input: &SearchInput) -> Result<(Vec<u8>, proto::InputRef), ProtocolError> {
    validate_search_input(input)?;
    let (bytes, sha256_hex) = encode_versioned(input, MAX_INPUT_BYTES)?;
    let input_ref = proto::InputRef {
        sha256_hex,
        length_bytes: bytes.len() as u64,
    };
    Ok((bytes, input_ref))
}

/// Verifies `expected_sha256` before decoding and validating a versioned [`SearchInput`].
pub fn decode_search_input(
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<SearchInput, ProtocolError> {
    let input: SearchInput = decode_versioned(bytes, expected_sha256, MAX_INPUT_BYTES)?;
    validate_search_input(&input)?;
    Ok(input)
}

/// Encodes a [`ShardResult`] into a versioned JSON envelope bounded by [`MAX_MESSAGE_BYTES`].
pub fn encode_search_result(result: &ShardResult) -> Result<Vec<u8>, ProtocolError> {
    validate_search_result(result)?;
    let (bytes, _) = encode_versioned(result, MAX_MESSAGE_BYTES as u64)?;
    Ok(bytes)
}

/// Decodes and validates a versioned [`ShardResult`] envelope bounded by [`MAX_MESSAGE_BYTES`].
pub fn decode_search_result(bytes: &[u8]) -> Result<ShardResult, ProtocolError> {
    let result: ShardResult = decode_versioned_envelope(bytes, MAX_MESSAGE_BYTES as u64)?;
    validate_search_result(&result)?;
    Ok(result)
}

/// Encodes an optimizer [`Problem`] into versioned bytes and its [`proto::InputRef`].
pub fn encode_problem(problem: &Problem) -> Result<(Vec<u8>, proto::InputRef), ProtocolError> {
    let (bytes, sha256_hex) = encode_versioned(problem, MAX_INPUT_BYTES)?;
    let input = proto::InputRef {
        sha256_hex,
        length_bytes: bytes.len() as u64,
    };
    Ok((bytes, input))
}

/// Verifies `expected_sha256` before decoding a versioned optimizer [`Problem`].
pub fn decode_problem(bytes: &[u8], expected_sha256: &str) -> Result<Problem, ProtocolError> {
    decode_versioned(bytes, expected_sha256, MAX_INPUT_BYTES)
}

/// Encodes an optimizer [`Solution`] into versioned bytes and its SHA-256 hex digest.
pub fn encode_solution(solution: &Solution) -> Result<(Vec<u8>, String), ProtocolError> {
    encode_versioned(solution, MAX_MESSAGE_BYTES as u64)
}

/// Verifies `expected_sha256` before decoding a versioned optimizer [`Solution`].
pub fn decode_solution(bytes: &[u8], expected_sha256: &str) -> Result<Solution, ProtocolError> {
    decode_versioned(bytes, expected_sha256, MAX_MESSAGE_BYTES as u64)
}

/// Serializes an [`Engine`] checkpoint using its native checksummed format and
/// returns the bytes with their SHA-256 hex digest.
pub fn encode_checkpoint(engine: &Engine) -> Result<(Vec<u8>, String), ProtocolError> {
    let bytes = engine
        .checkpoint()
        .map_err(ProtocolError::invalid_argument)?;
    if bytes.is_empty() {
        return Err(ProtocolError::invalid_argument(
            "checkpoint bytes must not be empty",
        ));
    }
    validate_message_len(bytes.len())?;
    let digest = sha256_hex(&bytes);
    Ok((bytes, digest))
}

/// Verifies `expected_sha256` and size limits before restoring an [`Engine`]
/// from its native checksummed checkpoint bytes.
pub fn decode_checkpoint(
    problem: &Problem,
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<Engine, ProtocolError> {
    if bytes.is_empty() {
        return Err(ProtocolError::invalid_argument(
            "checkpoint bytes must not be empty",
        ));
    }
    validate_message_len(bytes.len())?;
    verify_digest(bytes, expected_sha256)?;
    Engine::restore(problem, bytes).map_err(ProtocolError::invalid_argument)
}

/// Streaming assembler for content-addressed `FetchChunk` transfers.
///
/// Enforces strict sequential ordering, chunk and total length limits, overflow
/// checks, exact EOF framing, and full SHA-256 digest verification before any
/// assembled payload can be retrieved via [`ChunkAssembler::finish`].
pub struct ChunkAssembler {
    expected_sha256: String,
    expected_length: u64,
    next_offset: u64,
    hasher: Sha256,
    data: Vec<u8>,
    finished: bool,
    failed: bool,
}

impl ChunkAssembler {
    /// Creates an assembler bound to the validated digest and length of `input`.
    pub fn new(input: &proto::InputRef) -> Result<Self, ProtocolError> {
        validate_input_ref(input)?;
        let initial_cap = usize::try_from(input.length_bytes.min(INITIAL_CHUNK_CAPACITY as u64))
            .unwrap_or(INITIAL_CHUNK_CAPACITY);
        Ok(Self {
            expected_sha256: input.sha256_hex.clone(),
            expected_length: input.length_bytes,
            next_offset: 0,
            hasher: Sha256::new(),
            data: Vec::with_capacity(initial_cap),
            finished: false,
            failed: false,
        })
    }

    /// Number of verified sequential bytes received so far.
    pub fn bytes_received(&self) -> u64 {
        self.next_offset
    }

    /// Returns `true` only once EOF has been reached and the full digest verified.
    pub fn is_complete(&self) -> bool {
        self.finished
            && !self.failed
            && self.next_offset == self.expected_length
            && self.data.len() as u64 == self.expected_length
    }

    /// Appends the next sequential chunk.
    ///
    /// Returns `Ok(true)` when EOF completes and the full SHA-256 digest matches,
    /// or `Ok(false)` while additional chunks are still expected.
    pub fn push(&mut self, chunk: &proto::FetchChunkResponse) -> Result<bool, ProtocolError> {
        if self.failed {
            return Err(ProtocolError::failed_precondition(
                "chunk assembler has already failed integrity verification",
            ));
        }
        if self.finished {
            return Err(ProtocolError::failed_precondition(
                "chunk assembler has already completed",
            ));
        }
        self.validate_chunk(chunk)?;

        let end = chunk.offset + chunk.data.len() as u64;
        self.hasher.update(&chunk.data);
        self.data.extend_from_slice(&chunk.data);
        self.next_offset = end;

        if chunk.eof {
            let actual = format!("{:x}", self.hasher.clone().finalize());
            if actual != self.expected_sha256 {
                self.failed = true;
                self.finished = true;
                self.data.clear();
                return Err(ProtocolError::failed_precondition(format!(
                    "assembled input digest mismatch: expected {}, got {actual}",
                    self.expected_sha256
                )));
            }
            self.finished = true;
            return Ok(true);
        }

        Ok(false)
    }

    fn validate_chunk(&self, chunk: &proto::FetchChunkResponse) -> Result<(), ProtocolError> {
        validate_protocol_version(chunk.protocol_version)?;
        validate_sha256_hex(&chunk.sha256_hex)?;
        if chunk.sha256_hex != self.expected_sha256 {
            return Err(ProtocolError::failed_precondition(
                "chunk digest does not match expected input",
            ));
        }
        if chunk.total_length != self.expected_length {
            return Err(ProtocolError::failed_precondition(format!(
                "chunk total_length mismatch: expected {}, got {}",
                self.expected_length, chunk.total_length
            )));
        }
        if chunk.offset != self.next_offset {
            return Err(ProtocolError::failed_precondition(format!(
                "out-of-order chunk: expected offset {}, got {}",
                self.next_offset, chunk.offset
            )));
        }
        if chunk.data.len() > MAX_CHUNK_BYTES {
            return Err(ProtocolError::resource_exhausted(format!(
                "chunk data length {} exceeds max {MAX_CHUNK_BYTES}",
                chunk.data.len()
            )));
        }
        let chunk_len = u64::try_from(chunk.data.len())
            .map_err(|_| ProtocolError::invalid_argument("chunk length overflows u64"))?;
        let end = chunk
            .offset
            .checked_add(chunk_len)
            .ok_or_else(|| ProtocolError::invalid_argument("chunk end offset overflows u64"))?;
        if end > self.expected_length {
            return Err(ProtocolError::invalid_argument(
                "chunk extends past expected input length",
            ));
        }
        if chunk.eof {
            if end != self.expected_length {
                return Err(ProtocolError::invalid_argument(
                    "eof chunk is truncated before expected length",
                ));
            }
        } else if chunk.data.is_empty() || end >= self.expected_length {
            return Err(ProtocolError::invalid_argument(
                "non-eof chunk must be non-empty and end before expected length",
            ));
        }
        validate_encoded_message(chunk)?;
        Ok(())
    }

    /// Consumes the assembler and returns the fully verified payload bytes.
    pub fn finish(self) -> Result<Vec<u8>, ProtocolError> {
        if self.failed {
            return Err(ProtocolError::failed_precondition(
                "chunk transfer failed integrity verification",
            ));
        }
        if !self.finished || self.next_offset != self.expected_length {
            return Err(ProtocolError::failed_precondition(format!(
                "chunk transfer truncated: received {} of {} bytes",
                self.next_offset, self.expected_length
            )));
        }
        if self.data.len() as u64 != self.expected_length {
            return Err(ProtocolError::failed_precondition(
                "assembled payload length does not match expected length",
            ));
        }
        Ok(self.data)
    }
}
