use ballast_engine::agent_brain::{legacy_evidence as evidence, local_model as old};

#[test]
fn historical_enum_names_and_public_paths() {
    for (kind, wire) in [
        (evidence::Kind::Omlx, r#""omlx""#),
        (evidence::Kind::LlamaCpp, r#""llama_cpp""#),
        (evidence::Kind::LmStudio, r#""lm_studio""#),
        (evidence::Kind::Openai, r#""openai""#),
    ] {
        let legacy: old::Kind = kind;
        let current: evidence::Kind = legacy;
        assert_eq!(serde_json::to_string(&current).unwrap(), wire);
        assert_eq!(serde_json::from_str::<old::Kind>(wire).unwrap(), kind);
    }
    for (action, wire) in [
        (old::Action::Neutral, r#""neutral""#),
        (old::Action::Defensive, r#""defensive""#),
        (old::Action::Constructive, r#""constructive""#),
    ] {
        let current: evidence::Action = action;
        let legacy: old::Action = current;
        assert_eq!(serde_json::to_string(&legacy).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<evidence::Action>(wire).unwrap(),
            action
        );
    }
    assert_eq!(evidence::Action::default(), old::Action::Neutral);
}

#[test]
fn historical_features_preserve_populated_and_null_scores() {
    let full = r#"{"trend":5,"range":4,"disrupted":3,"bullish":2,"bearish":1,"fear_greed":64,"macro_window":true}"#;
    let empty = r#"{"trend":0,"range":0,"disrupted":0,"bullish":0,"bearish":0,"fear_greed":null,"macro_window":false}"#;
    for wire in [full, empty] {
        let legacy: old::ContextFeatures = serde_json::from_str(wire).unwrap();
        let current: evidence::ContextFeatures = legacy;
        let back: old::ContextFeatures = current;
        assert_eq!(serde_json::to_string(&current).unwrap(), wire);
        assert_eq!(serde_json::to_string(&back).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<evidence::ContextFeatures>(wire).unwrap(),
            back
        );
    }
    assert_eq!(
        serde_json::to_string(&evidence::ContextFeatures::default()).unwrap(),
        empty
    );
}

#[test]
fn historical_status_preserves_all_optional_values_and_nulls() {
    let full = r#"{"mode":"synthetic","model":"fixture","provider":"llama_cpp","action":"defensive","latency_ms":17,"error":"synthetic","observed_at_utc":"2026-01-01T00:00:00Z","completed_at_utc":"2026-01-01T00:00:01Z","expires_at_utc":"2026-01-01T00:02:00Z"}"#;
    let empty = r#"{"mode":"","model":null,"provider":null,"action":"neutral","latency_ms":null,"error":null,"observed_at_utc":null,"completed_at_utc":null,"expires_at_utc":null}"#;
    for wire in [full, empty] {
        let current: evidence::ModelStatus = serde_json::from_str(wire).unwrap();
        let legacy: old::ModelStatus = current;
        assert_eq!(serde_json::to_string(&legacy).unwrap(), wire);
        let back: evidence::ModelStatus = legacy;
        assert_eq!(serde_json::to_string(&back).unwrap(), wire);
        assert_eq!(
            serde_json::from_str::<old::ModelStatus>(wire).unwrap(),
            back
        );
    }
    assert_eq!(
        serde_json::to_string(&old::ModelStatus::default()).unwrap(),
        empty
    );
}
