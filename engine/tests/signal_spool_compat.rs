use ballast_engine::agent_client as legacy;
use ballast_engine::signal::{Side, Venue};
use ballast_engine::signal_spool::{
    self, SignalDocumentV1, SignalHorizon, SignalIntent, SignalSource,
};
use std::any::TypeId;

const WIRE: &str = concat!(
    r#"{"signal_id":"466e46bc-2c3f-42ae-adc9-7211594c00bd","#,
    r#""emitted_at":"2026-01-01T12:30:00Z","source":"strategy","venue":"paper","#,
    r#""symbol":"TEST/GBP","base_asset":"TEST","quote_asset":"GBP","side":"buy","#,
    r#""intent":"enter","confidence":0.75,"horizon":"intraday","#,
    r#""rationale":"synthetic fixture","suggested_notional_quote":"12.3400"}"#
);

fn sample() -> SignalDocumentV1 {
    SignalDocumentV1 {
        signal_id: "466e46bc-2c3f-42ae-adc9-7211594c00bd".into(),
        emitted_at: "2026-01-01T12:30:00Z".into(),
        source: SignalSource::Strategy,
        venue: Venue::Paper,
        symbol: "TEST/GBP".into(),
        base_asset: "TEST".into(),
        quote_asset: "GBP".into(),
        side: Side::Buy,
        intent: SignalIntent::Enter,
        confidence: 0.75,
        horizon: SignalHorizon::Intraday,
        rationale: "synthetic fixture".into(),
        suggested_notional_quote: Some("12.3400".into()),
    }
}

#[test]
fn legacy_exports_are_the_shared_types() {
    fn identical<A: 'static, B: 'static>() {
        assert_eq!(TypeId::of::<A>(), TypeId::of::<B>());
    }

    identical::<legacy::SignalSource, SignalSource>();
    identical::<legacy::SignalIntent, SignalIntent>();
    identical::<legacy::SignalHorizon, SignalHorizon>();
    identical::<legacy::SignalDocumentV1, SignalDocumentV1>();
    identical::<legacy::SpoolQueue, signal_spool::SpoolQueue>();
    identical::<legacy::SpoolRecoveryReport, signal_spool::SpoolRecoveryReport>();
}

#[test]
fn both_paths_preserve_exact_signal_bytes() {
    let old: legacy::SignalDocumentV1 = serde_json::from_str(WIRE).unwrap();
    let shared: SignalDocumentV1 = serde_json::from_str(WIRE).unwrap();
    assert_eq!(old, sample());
    assert_eq!(shared, sample());
    assert_eq!(serde_json::to_vec(&old).unwrap(), WIRE.as_bytes());
    assert_eq!(serde_json::to_vec(&shared).unwrap(), WIRE.as_bytes());

    let mut without = sample();
    without.suggested_notional_quote = None;
    let omitted = WIRE.replace(r#","suggested_notional_quote":"12.3400""#, "");
    assert_eq!(serde_json::to_string(&without).unwrap(), omitted);
    assert_eq!(
        serde_json::from_str::<SignalDocumentV1>(&omitted).unwrap(),
        without
    );
    let extra = WIRE.replacen('{', r#"{"unknown":0,"#, 1);
    assert!(serde_json::from_str::<SignalDocumentV1>(&extra).is_err());
}

fn check_validation(doc: SignalDocumentV1, valid: bool) {
    assert_eq!(SignalDocumentV1::validate(&doc).is_ok(), valid);
    assert_eq!(legacy::SignalDocumentV1::validate(&doc).is_ok(), valid);
}

#[test]
fn valid_documents_include_confidence_and_decimal_boundaries() {
    check_validation(sample(), true);
    for confidence in [0.0, 1.0] {
        for amount in [None, Some("0"), Some("0.00000001"), Some("25")] {
            check_validation(
                SignalDocumentV1 {
                    confidence,
                    rationale: "x".repeat(2000),
                    suggested_notional_quote: amount.map(String::from),
                    ..sample()
                },
                true,
            );
        }
    }
}

#[test]
fn rejects_invalid_identity_time_symbol_and_assets() {
    for doc in [
        SignalDocumentV1 {
            signal_id: "invalid".into(),
            ..sample()
        },
        SignalDocumentV1 {
            emitted_at: "2026-02-30T12:00:00Z".into(),
            ..sample()
        },
        SignalDocumentV1 {
            symbol: "TEST-GBP".into(),
            ..sample()
        },
        SignalDocumentV1 {
            base_asset: "OTHER".into(),
            ..sample()
        },
        SignalDocumentV1 {
            quote_asset: "USD".into(),
            ..sample()
        },
        SignalDocumentV1 {
            symbol: "test/GBP".into(),
            base_asset: "test".into(),
            ..sample()
        },
    ] {
        check_validation(doc, false);
    }
}

#[test]
fn rejects_invalid_confidence_rationale_and_decimal_text() {
    for confidence in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
        check_validation(
            SignalDocumentV1 {
                confidence,
                ..sample()
            },
            false,
        );
    }
    for rationale in [String::new(), "x".repeat(2001)] {
        check_validation(
            SignalDocumentV1 {
                rationale,
                ..sample()
            },
            false,
        );
    }
    for amount in ["", "-1", "01", ".5", "2.", "1e2", "0.123456789", "4.x"] {
        check_validation(
            SignalDocumentV1 {
                suggested_notional_quote: Some(amount.into()),
                ..sample()
            },
            false,
        );
    }
}
