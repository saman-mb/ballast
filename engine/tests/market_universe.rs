use ballast_engine::{
    config::{load_allowlist_yaml, ConfigError},
    validate_signal, Allowlist, KillSwitch, Side, Signal, SignalReject, Venue,
};
use std::path::Path;

#[test]
fn market_research_cannot_grant_paper_trading_permission() {
    let path = Path::new("../config/market-lab.json");
    let catalog: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).expect("missing research catalog")).unwrap();
    let markets = catalog["markets"].as_object().unwrap();
    for pair in ["BTC/GBP", "ETH/GBP", "SOL/GBP", "XRP/GBP"] {
        assert!(markets.contains_key(pair), "missing control {pair}");
    }
    assert!(matches!(
        load_allowlist_yaml(path),
        Err(ConfigError::InvalidFile(_))
    ));

    let reviewed = load_allowlist_yaml(Path::new("../config/allowlist.example.yaml")).unwrap();
    let defaults = Allowlist::example_liquid_crypto();
    let clear = KillSwitch::clear("isolated signal validation").unwrap();
    for symbol in markets.keys() {
        let signal = Signal {
            signal_id: "research-boundary".into(),
            symbol: symbol.clone(),
            side: Side::Buy,
            venue: Venue::Paper,
        };
        let expected = match symbol.as_str() {
            "BTC/GBP" | "ETH/GBP" => Ok(()),
            _ => Err(SignalReject::SymbolNotAllowlisted),
        };
        for (profile, allowlist) in [("reviewed", &reviewed), ("default", &defaults)] {
            assert_eq!(
                validate_signal(&signal, allowlist, &clear),
                expected,
                "{profile} {symbol}"
            );
        }
    }
}
