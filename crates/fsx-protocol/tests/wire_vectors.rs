// SPDX-License-Identifier: GPL-3.0-only
//! Conformance test verifying `schemas/wire/vectors.json` against the real
//! `fsx-protocol` frame codec, strict JSON parser, and `fsx-types` validators.

use fsx_protocol::{Decoder, FrameError, MAX_FRAME, WIRE, encode, parse_object};
use fsx_types::{Amount, Balance, OperationId, Sequence, WorldId, check_token};
use serde::Deserialize;

#[derive(Deserialize)]
struct VectorFile {
    frame_valid: Vec<ValidFrame>,
    frame_invalid: Vec<InvalidFrame>,
    types_valid: Vec<TypeVector>,
    types_invalid: Vec<TypeVector>,
}

#[derive(Deserialize)]
struct ValidFrame {
    name: String,
    payload: String,
}

#[derive(Deserialize)]
struct InvalidFrame {
    name: String,
    expected_error: String,
    payload: String,
}

#[derive(Deserialize)]
struct TypeVector {
    #[serde(rename = "type")]
    kind: String,
    value: String,
}

fn load_vectors() -> VectorFile {
    let raw = include_str!("../../../schemas/wire/vectors.json");
    serde_json::from_str(raw).expect("schemas/wire/vectors.json must parse cleanly")
}

fn check_type(kind: &str, value: &str) -> bool {
    match kind {
        "operation_id" => OperationId::parse(value).is_ok(),
        "world_id" => WorldId::parse(value).is_ok(),
        "amount" => Amount::parse(value).is_ok(),
        "balance" => Balance::parse(value).is_ok(),
        "sequence" => Sequence::parse(value).is_ok(),
        "token" => check_token("token", value).is_ok(),
        other => panic!("unknown vector type {other}"),
    }
}

#[test]
fn valid_frame_vectors_round_trip_and_parse() {
    let vectors = load_vectors();
    for v in &vectors.frame_valid {
        let framed = encode(v.payload.as_bytes(), MAX_FRAME)
            .unwrap_or_else(|e| panic!("{}: encode failed: {e:?}", v.name));
        let mut decoder = Decoder::new(MAX_FRAME);
        let mut out = Vec::new();
        decoder
            .push(&framed, &mut out)
            .unwrap_or_else(|e| panic!("{}: decode failed: {e:?}", v.name));
        assert_eq!(out.len(), 1, "{}: expected one decoded frame", v.name);
        assert_eq!(out[0], v.payload.as_bytes(), "{}: payload mismatch", v.name);
        parse_object(&out[0], WIRE)
            .unwrap_or_else(|e| panic!("{}: parse_object failed: {e}", v.name));
    }
}

#[test]
fn invalid_frame_vectors_fail_with_expected_error() {
    let vectors = load_vectors();
    for v in &vectors.frame_invalid {
        if v.expected_error == "ZERO_LENGTH" {
            let err = encode(v.payload.as_bytes(), MAX_FRAME)
                .expect_err(&format!("{}: expected ZERO_LENGTH", v.name));
            assert_eq!(err, FrameError::ZeroLength, "{}", v.name);
            continue;
        }
        let err = parse_object(v.payload.as_bytes(), WIRE).expect_err(&format!(
            "{}: expected parse error {}",
            v.name, v.expected_error
        ));
        assert_eq!(err.to_string(), v.expected_error, "{}", v.name);
    }
}

#[test]
fn wire_type_vectors_match_fsx_types() {
    let vectors = load_vectors();
    for v in &vectors.types_valid {
        assert!(
            check_type(&v.kind, &v.value),
            "expected valid {} {:?}",
            v.kind,
            v.value
        );
    }
    for v in &vectors.types_invalid {
        assert!(
            !check_type(&v.kind, &v.value),
            "expected invalid {} {:?}",
            v.kind,
            v.value
        );
    }
}
