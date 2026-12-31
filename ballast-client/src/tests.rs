use super::*;

#[test]
fn refuses_wrong_identity_and_unknown_version() {
    let mut s = Session {
        version: VERSION,
        session_id: "session".into(),
        secret: "a".repeat(64),
        port: 0,
    };
    assert!(Client::from_session(s.clone()).is_err());
    s.port = 100;
    s.version += 1;
    assert!(Client::from_session(s.clone()).is_err());
    s.version = VERSION;
    let client = Client::from_session(s).unwrap();
    let mut reply = Response {
        version: VERSION,
        session_id: "stale".into(),
        nonce: "current".into(),
        revision: 0,
        result: Ok(Payload::Ack("accepted".into())),
    };
    assert!(client.verify("current", &reply).is_err());
    reply.session_id = client.session_id().to_owned();
    assert!(client.verify("another", &reply).is_err());
    client.verify("current", &reply).unwrap();
}
