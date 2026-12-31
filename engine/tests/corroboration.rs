use ballast_engine::agent_brain::legacy_evidence::{Action, ContextFeatures};
use ballast_engine::agent_brain::local_model::{
    Action as LegacyAction, ContextFeatures as LegacyContextFeatures,
};

const CLEAR: ContextFeatures = ContextFeatures {
    trend: 3,
    range: 2,
    disrupted: 0,
    bullish: 2,
    bearish: 1,
    fear_greed: Some(61),
    macro_window: false,
};

fn check(features: ContextFeatures, constructive: bool) {
    let legacy: LegacyContextFeatures = features;
    let current: ContextFeatures = legacy;
    let old_action: LegacyAction = Action::Constructive;
    let action: Action = old_action;
    assert_eq!(current.permits(action), constructive, "{current:?}");
    assert_eq!(legacy.permits(old_action), constructive, "{legacy:?}");
    assert!(current.permits(Action::Neutral));
    assert!(legacy.permits(LegacyAction::Neutral));
    assert!(current.permits(Action::Defensive));
    assert!(legacy.permits(LegacyAction::Defensive));
}

#[test]
fn every_combination_of_independent_gates() {
    // Each set bit introduces one failure. Index zero has all five gates clear.
    const EXPECTED: [bool; 32] = [
        true, false, false, false, false, false, false, false, false, false, false, false, false,
        false, false, false, false, false, false, false, false, false, false, false, false, false,
        false, false, false, false, false, false,
    ];
    for (mask, expected) in EXPECTED.into_iter().enumerate() {
        let mut features = CLEAR;
        features.macro_window = mask & 1 != 0;
        if mask & 2 != 0 {
            features.disrupted = 1;
        }
        if mask & 4 != 0 {
            features.range = features.trend;
        }
        if mask & 8 != 0 {
            features.bearish = features.bullish;
        }
        if mask & 16 != 0 {
            features.fear_greed = None;
        }
        check(features, expected);
    }
    check(ContextFeatures { range: 4, ..CLEAR }, false);
    check(
        ContextFeatures {
            bearish: 3,
            ..CLEAR
        },
        false,
    );
}

#[test]
fn every_score_and_explicit_endpoints() {
    const ALLOWED: [u8; 45] = [
        56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78,
        79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95, 96, 97, 98, 99, 100,
    ];
    for score in u8::MIN..=u8::MAX {
        check(
            ContextFeatures {
                fear_greed: Some(score),
                ..CLEAR
            },
            ALLOWED.contains(&score),
        );
    }
    for (score, expected) in [(55, false), (56, true), (100, true), (101, false)] {
        check(
            ContextFeatures {
                fear_greed: Some(score),
                ..CLEAR
            },
            expected,
        );
    }
}
