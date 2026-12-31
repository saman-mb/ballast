use super::*;

#[test]
fn authenticated_frames_bind_message_and_direction() {
    let request = Request {
        version: VERSION,
        session_id: "session".into(),
        nonce: "unique".into(),
        operation: Operation::Snapshot,
    };
    let mut bytes = encode(b"key", REQUEST, &request).unwrap();
    assert_eq!(decode::<Request>(b"key", REQUEST, &bytes).unwrap(), request);
    assert!(decode::<Request>(b"other", REQUEST, &bytes).is_err());
    assert!(decode::<Request>(b"key", RESPONSE, &bytes).is_err());
    bytes[0] ^= 1;
    assert!(decode::<Request>(b"key", REQUEST, &bytes).is_err());
    assert!(decode::<Request>(b"key", REQUEST, &[]).is_err());
}

#[test]
fn strict_command_format() {
    assert!(
        serde_json::from_str::<Command>(r#"{"type":"halt","reason":"ok","live":true}"#).is_err()
    );
    assert!(serde_json::from_str::<Command>(r#"{"type":"withdraw"}"#).is_err());
    assert!(serde_json::from_str::<Command>(r#"{"type":"clear"}"#).is_err());
}

#[test]
fn shutdown_cannot_select_a_process_or_ledger() {
    assert!(serde_json::from_str::<Command>(r#"{"type":"shutdown","pid":13}"#).is_err());
}

#[test]
fn only_complete_paper_snapshots_are_valid() {
    assert!(serde_json::from_str::<SessionMode>(r#""live""#).is_err());
    assert!(serde_json::from_str::<Snapshot>(r#"{"mode":"paper","revision":0}"#).is_err());
    assert!(serde_json::from_str::<Payload>(r#"{"type":"ack","data":7}"#).is_err());
}
