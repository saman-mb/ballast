//! Live credential boundary, fail-closed secret loading, and startup preflight.
//!
//! Broker credentials are read inside the engine process only, from
//! environment variables or the OS keychain. They are never serialized,
//! logged, written to SQLite or audit events, or passed to `agent/`. Live
//! routing stays disabled until a separately reviewed change wires an
//! authenticated live broker and flips `enforce_scaffold_mode`.

pub mod coinbase;
pub mod kraken;

use crate::config::TradingMode;
use crate::kill_switch::KillSwitch;
use crate::ledger::PaperLedger;
use serde::Deserialize;
use std::fmt;
use std::path::Path;

/// Reviewed Keychain service label (`config/.env.example`).
pub const KEYCHAIN_SERVICE_DEFAULT: &str = "ballast";
/// Reviewed Kraken Keychain account label (`config/.env.example`).
pub const KRAKEN_KEYCHAIN_ACCOUNT_DEFAULT: &str = "kraken-trade-only";
/// Reviewed Coinbase Advanced Keychain account label (`config/.env.example`).
pub const COINBASE_KEYCHAIN_ACCOUNT_DEFAULT: &str = "coinbase-advanced-trade-only";
/// Default recorded Phase 1 go/no-go review path. The file is absent until a
/// reviewed soak pass is recorded, so preflight fails closed by default.
pub const DEFAULT_SOAK_REVIEW_PATH: &str = "config/soak-review.yaml";

/// Live venues the credential boundary knows about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveVenue {
    Kraken,
    CoinbaseAdvanced,
}

impl LiveVenue {
    /// Parse the venue name used by the daemon and preflight CLI.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "kraken" => Ok(Self::Kraken),
            "coinbase" | "coinbase_advanced" | "coinbase-advanced" => Ok(Self::CoinbaseAdvanced),
            other => Err(format!("unknown live venue: {other}")),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kraken => "kraken",
            Self::CoinbaseAdvanced => "coinbase_advanced",
        }
    }
}

impl fmt::Display for LiveVenue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Non-secret Keychain / environment labels for per-venue credentials.
///
/// Only labels live in configuration (`config/.env.example`); secret values
/// are looked up at the moment of use. Each venue label names a credential
/// pair stored as `<label>-key` and `<label>-secret`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialLabels {
    pub service: String,
    pub kraken_account: String,
    pub coinbase_account: String,
}

impl Default for CredentialLabels {
    fn default() -> Self {
        Self {
            service: KEYCHAIN_SERVICE_DEFAULT.to_owned(),
            kraken_account: KRAKEN_KEYCHAIN_ACCOUNT_DEFAULT.to_owned(),
            coinbase_account: COINBASE_KEYCHAIN_ACCOUNT_DEFAULT.to_owned(),
        }
    }
}

impl CredentialLabels {
    /// Read label overrides from the process environment, keeping defaults.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Build labels from a lookup closure (testable without mutating env).
    #[must_use]
    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        fn label(lookup: &dyn Fn(&str) -> Option<String>, name: &str, default: &str) -> String {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| default.to_owned())
        }
        Self {
            service: label(
                &lookup,
                "BALLAST_KEYCHAIN_SERVICE",
                KEYCHAIN_SERVICE_DEFAULT,
            ),
            kraken_account: label(
                &lookup,
                "BALLAST_KRAKEN_KEYCHAIN_ACCOUNT",
                KRAKEN_KEYCHAIN_ACCOUNT_DEFAULT,
            ),
            coinbase_account: label(
                &lookup,
                "BALLAST_COINBASE_KEYCHAIN_ACCOUNT",
                COINBASE_KEYCHAIN_ACCOUNT_DEFAULT,
            ),
        }
    }

    #[must_use]
    pub fn account_for(&self, venue: LiveVenue) -> &str {
        match venue {
            LiveVenue::Kraken => &self.kraken_account,
            LiveVenue::CoinbaseAdvanced => &self.coinbase_account,
        }
    }

    /// Secret references for one venue. The base account label maps to a
    /// credential pair (`<label>-key` and `<label>-secret`) in the keychain
    /// and to `BALLAST_<VENUE>_API_KEY` / `BALLAST_<VENUE>_API_SECRET` as
    /// optional environment overrides.
    #[must_use]
    pub fn venue_refs(&self, venue: LiveVenue) -> VenueCredentialRefs {
        let (base, prefix) = match venue {
            LiveVenue::Kraken => (&self.kraken_account, "BALLAST_KRAKEN"),
            LiveVenue::CoinbaseAdvanced => (&self.coinbase_account, "BALLAST_COINBASE"),
        };
        VenueCredentialRefs {
            api_key: SecretRef {
                service: self.service.clone(),
                account: format!("{base}-key"),
                env_var: format!("{prefix}_API_KEY"),
            },
            api_secret: SecretRef {
                service: self.service.clone(),
                account: format!("{base}-secret"),
                env_var: format!("{prefix}_API_SECRET"),
            },
        }
    }
}

/// One non-secret reference to a credential value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub service: String,
    pub account: String,
    pub env_var: String,
}

/// Key and secret references for one live venue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VenueCredentialRefs {
    pub api_key: SecretRef,
    pub api_secret: SecretRef,
}

/// Closed failure set for secret lookup. Carries no secret material or
/// subprocess output so a source cannot leak values through error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretReadError {
    Missing,
    Empty,
    Unreadable,
}

impl fmt::Display for SecretReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "missing",
            Self::Empty => "empty",
            Self::Unreadable => "unreadable",
        })
    }
}

impl std::error::Error for SecretReadError {}

/// A live credential value. Debug output is always redacted; the type has no
/// `Display` or serde implementation, so it cannot be printed or persisted by
/// accident. Callers obtain the raw value only through [`SecretString::expose`].
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    /// Validate and wrap a secret. Missing whitespace-only values are refused.
    pub fn new(raw: impl Into<String>) -> Result<Self, SecretReadError> {
        let trimmed = raw.into().trim().to_owned();
        if trimmed.is_empty() {
            return Err(SecretReadError::Empty);
        }
        Ok(Self(trimmed))
    }

    /// Expose the raw secret to the signed execution adapter only.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

/// Source of live credential values.
///
/// Implementations return a closed [`SecretReadError`]; no secret value or
/// raw keychain stderr can flow into error messages.
pub trait SecretSource: Send + Sync {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError>;
}

/// Read a secret from a process environment variable named by the reference.
#[derive(Debug, Default, Clone, Copy)]
pub struct EnvSecretSource;

impl SecretSource for EnvSecretSource {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError> {
        match std::env::var(&reference.env_var) {
            Ok(raw) => SecretString::new(raw),
            Err(std::env::VarError::NotPresent) => Err(SecretReadError::Missing),
            Err(std::env::VarError::NotUnicode(_)) => Err(SecretReadError::Unreadable),
        }
    }
}

/// Read a secret from the OS keychain: macOS Keychain via `security` under the
/// `ballast` service, or the host secret service via `secret-tool` on Linux.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeychainSecretSource;

impl SecretSource for KeychainSecretSource {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError> {
        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("security")
                .args([
                    "find-generic-password",
                    "-s",
                    &reference.service,
                    "-a",
                    &reference.account,
                    "-w",
                ])
                .output()
                .map_err(|_| SecretReadError::Unreadable)?;
            parse_secret_output(output.status.code(), &output.stdout, 44)
        }
        #[cfg(target_os = "linux")]
        {
            // No secret-service tool on the host means no secret could be
            // found: report `Missing`, not `Unreadable`, so the preflight
            // reason stays `secret_missing` on Linux hosts without the
            // secret service (fail-closed either way).
            let output = std::process::Command::new("secret-tool")
                .args([
                    "lookup",
                    "service",
                    &reference.service,
                    "account",
                    &reference.account,
                ])
                .output()
                .map_err(|_| SecretReadError::Missing)?;
            parse_secret_output(output.status.code(), &output.stdout, 1)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = reference;
            Err(SecretReadError::Unreadable)
        }
    }
}

fn parse_secret_output(
    status_code: Option<i32>,
    stdout: &[u8],
    missing_code: i32,
) -> Result<SecretString, SecretReadError> {
    match status_code {
        Some(0) => {
            let text = std::str::from_utf8(stdout).map_err(|_| SecretReadError::Unreadable)?;
            SecretString::new(text)
        }
        Some(code) if code == missing_code => Err(SecretReadError::Missing),
        _ => Err(SecretReadError::Unreadable),
    }
}

/// Default engine source: environment override first, then OS keychain.
///
/// An environment variable that is present but empty fails closed instead of
/// falling through to the keychain.
#[derive(Debug, Default, Clone, Copy)]
pub struct EngineSecretSource;

impl SecretSource for EngineSecretSource {
    fn load(&self, reference: &SecretRef) -> Result<SecretString, SecretReadError> {
        match EnvSecretSource.load(reference) {
            Err(SecretReadError::Missing) => KeychainSecretSource.load(reference),
            other => other,
        }
    }
}

/// Loaded API key and secret for one venue. Debug output is redacted.
#[derive(Clone)]
pub struct VenueCredentials {
    api_key: SecretString,
    api_secret: SecretString,
}

impl VenueCredentials {
    #[must_use]
    pub fn api_key(&self) -> &SecretString {
        &self.api_key
    }

    #[must_use]
    pub fn api_secret(&self) -> &SecretString {
        &self.api_secret
    }
}

impl fmt::Debug for VenueCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VenueCredentials")
            .field("api_key", &"[REDACTED]")
            .field("api_secret", &"[REDACTED]")
            .finish()
    }
}

/// Which credential field failed to load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialField {
    ApiKey,
    ApiSecret,
}

impl fmt::Display for CredentialField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApiKey => "api_key",
            Self::ApiSecret => "api_secret",
        })
    }
}

/// Fail-closed credential loading error. Carries only venue/field/reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretLoadError {
    Missing {
        venue: LiveVenue,
        field: CredentialField,
    },
    Empty {
        venue: LiveVenue,
        field: CredentialField,
    },
    Unreadable {
        venue: LiveVenue,
        field: CredentialField,
    },
}

impl fmt::Display for SecretLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { venue, field } => {
                write!(f, "missing credential {field} for venue {venue}")
            }
            Self::Empty { venue, field } => {
                write!(f, "empty credential {field} for venue {venue}")
            }
            Self::Unreadable { venue, field } => {
                write!(f, "unreadable credential {field} for venue {venue}")
            }
        }
    }
}

impl std::error::Error for SecretLoadError {}

fn load_field(
    reference: &SecretRef,
    venue: LiveVenue,
    field: CredentialField,
    source: &dyn SecretSource,
) -> Result<SecretString, SecretLoadError> {
    source.load(reference).map_err(|error| match error {
        SecretReadError::Missing => SecretLoadError::Missing { venue, field },
        SecretReadError::Empty => SecretLoadError::Empty { venue, field },
        SecretReadError::Unreadable => SecretLoadError::Unreadable { venue, field },
    })
}

/// Load one venue's credential pair fail-closed.
pub fn load_venue_credentials(
    venue: LiveVenue,
    labels: &CredentialLabels,
    source: &dyn SecretSource,
) -> Result<VenueCredentials, SecretLoadError> {
    let refs = labels.venue_refs(venue);
    let api_key = load_field(&refs.api_key, venue, CredentialField::ApiKey, source)?;
    let api_secret = load_field(&refs.api_secret, venue, CredentialField::ApiSecret, source)?;
    Ok(VenueCredentials {
        api_key,
        api_secret,
    })
}

/// Recorded Phase 1 soak go/no-go decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoakDecision {
    Pass,
    Fail,
    Pending,
}

/// The eight Phase 1 gates from `docs/go-no-go-review-template.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoakGates {
    pub net_pnl_positive: bool,
    pub green_active_days: bool,
    pub non_red_days: bool,
    pub worst_day: bool,
    pub profit_factor: bool,
    pub fee_drag: bool,
    pub uptime: bool,
    pub zero_panics: bool,
}

impl SoakGates {
    #[must_use]
    pub const fn all_passed(&self) -> bool {
        self.net_pnl_positive
            && self.green_active_days
            && self.non_red_days
            && self.worst_day
            && self.profit_factor
            && self.fee_drag
            && self.uptime
            && self.zero_panics
    }
}

/// Recorded Phase 1 soak review. A recorded pass is necessary but not
/// sufficient: `enforce_scaffold_mode` still refuses live mode.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoakReview {
    pub review_version: u32,
    pub decision: SoakDecision,
    pub gates: SoakGates,
}

/// Why a recorded soak review could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoakReviewLoadError {
    Missing,
    Unreadable,
    Invalid,
}

impl SoakReview {
    /// Load and validate a recorded review from disk.
    pub fn load(path: &Path) -> Result<Self, SoakReviewLoadError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::parse_yaml(&raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(SoakReviewLoadError::Missing)
            }
            Err(_) => Err(SoakReviewLoadError::Unreadable),
        }
    }

    /// Parse a recorded review fail-closed. Unknown fields and wrong versions
    /// are invalid.
    pub fn parse_yaml(raw: &str) -> Result<Self, SoakReviewLoadError> {
        let review: Self = serde_yaml::from_str(raw).map_err(|_| SoakReviewLoadError::Invalid)?;
        if review.review_version != 1 {
            return Err(SoakReviewLoadError::Invalid);
        }
        Ok(review)
    }

    #[must_use]
    pub fn is_passing(&self) -> bool {
        self.review_version == 1 && self.decision == SoakDecision::Pass && self.gates.all_passed()
    }
}

/// Key scopes reported by a venue. `can_withdraw` and `can_transfer` must be
/// false for a trade-only key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyScope {
    pub can_trade: bool,
    pub can_withdraw: bool,
    pub can_transfer: bool,
}

impl KeyScope {
    #[must_use]
    pub const fn trade_only() -> Self {
        Self {
            can_trade: true,
            can_withdraw: false,
            can_transfer: false,
        }
    }

    #[must_use]
    pub const fn is_trade_only(&self) -> bool {
        self.can_trade && !self.can_withdraw && !self.can_transfer
    }
}

/// Closed scope-query failure. Unqueryable venues fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeProbeError {
    Unqueryable,
}

impl fmt::Display for ScopeProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("key scope cannot be queried")
    }
}

impl std::error::Error for ScopeProbeError {}

/// Venue key-scope check. The real Kraken (#30) and Coinbase (#31) adapter
/// implementations plug in here; until then the engine uses the fail-closed
/// [`UnqueryableScopeProbe`].
pub trait TradeOnlyScopeProbe: Send + Sync {
    fn query_key_scope(&self, venue: LiveVenue) -> Result<KeyScope, ScopeProbeError>;
}

/// Fail-closed default probe: scope cannot be queried yet, so preflight fails.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnqueryableScopeProbe;

impl TradeOnlyScopeProbe for UnqueryableScopeProbe {
    fn query_key_scope(&self, _venue: LiveVenue) -> Result<KeyScope, ScopeProbeError> {
        Err(ScopeProbeError::Unqueryable)
    }
}

/// One item on the live startup checklist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightCheck {
    ExplicitLiveFlag,
    SoakReviewPassed,
    CredentialsLoaded,
    TradeOnlyScope,
    KillSwitchEngagedAtStartup,
}

impl PreflightCheck {
    pub const ALL: [Self; 5] = [
        Self::ExplicitLiveFlag,
        Self::SoakReviewPassed,
        Self::CredentialsLoaded,
        Self::TradeOnlyScope,
        Self::KillSwitchEngagedAtStartup,
    ];

    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::ExplicitLiveFlag => "explicit_live_flag",
            Self::SoakReviewPassed => "soak_review_passed",
            Self::CredentialsLoaded => "credentials_loaded",
            Self::TradeOnlyScope => "trade_only_scope",
            Self::KillSwitchEngagedAtStartup => "kill_switch_engaged_at_startup",
        }
    }
}

/// Enumerated refusal reasons. No variant carries secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightFailure {
    LiveFlagMissing,
    SoakReviewMissing {
        path: String,
    },
    SoakReviewUnreadable,
    SoakReviewInvalid,
    SoakReviewFailed,
    CredentialsMissing {
        venue: LiveVenue,
        field: CredentialField,
    },
    CredentialsEmpty {
        venue: LiveVenue,
        field: CredentialField,
    },
    CredentialsUnreadable {
        venue: LiveVenue,
        field: CredentialField,
    },
    ScopeUnqueryable,
    ScopeWithdrawalEnabled,
    ScopeTransferEnabled,
    KeyTradeDisabled,
    KillSwitchNotEngagedAtStartup,
    KillSwitchStateUnreadable,
}

impl PreflightFailure {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::LiveFlagMissing => "live_flag_missing",
            Self::SoakReviewMissing { .. } => "soak_review_missing",
            Self::SoakReviewUnreadable => "soak_review_unreadable",
            Self::SoakReviewInvalid => "soak_review_invalid",
            Self::SoakReviewFailed => "soak_review_failed",
            Self::CredentialsMissing { .. } => "secret_missing",
            Self::CredentialsEmpty { .. } => "secret_empty",
            Self::CredentialsUnreadable { .. } => "secret_unreadable",
            Self::ScopeUnqueryable => "scope_unqueryable",
            Self::ScopeWithdrawalEnabled => "withdrawal_scope_enabled",
            Self::ScopeTransferEnabled => "transfer_scope_enabled",
            Self::KeyTradeDisabled => "trade_scope_disabled",
            Self::KillSwitchNotEngagedAtStartup => "kill_switch_not_engaged_at_startup",
            Self::KillSwitchStateUnreadable => "kill_switch_state_unreadable",
        }
    }
}

impl fmt::Display for PreflightFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LiveFlagMissing => f.write_str("live mode requires the explicit --live flag"),
            Self::SoakReviewMissing { path } => {
                write!(f, "missing recorded soak review at {path}")
            }
            Self::SoakReviewUnreadable => f.write_str("recorded soak review is unreadable"),
            Self::SoakReviewInvalid => f.write_str("recorded soak review is invalid"),
            Self::SoakReviewFailed => {
                f.write_str("recorded soak review is not a passing go/no-go decision")
            }
            Self::CredentialsMissing { venue, field } => {
                write!(f, "missing credential {field} for venue {venue}")
            }
            Self::CredentialsEmpty { venue, field } => {
                write!(f, "empty credential {field} for venue {venue}")
            }
            Self::CredentialsUnreadable { venue, field } => {
                write!(f, "unreadable credential {field} for venue {venue}")
            }
            Self::ScopeUnqueryable => {
                f.write_str("key scope cannot be queried; refusing live mode")
            }
            Self::ScopeWithdrawalEnabled => {
                f.write_str("key has withdrawal permission; trade-only key required")
            }
            Self::ScopeTransferEnabled => {
                f.write_str("key has transfer permission; trade-only key required")
            }
            Self::KeyTradeDisabled => {
                f.write_str("key does not report trade permission; refusing live mode")
            }
            Self::KillSwitchNotEngagedAtStartup => {
                f.write_str("kill switch is not engaged at process start")
            }
            Self::KillSwitchStateUnreadable => {
                f.write_str("kill switch start state could not be read")
            }
        }
    }
}

impl std::error::Error for PreflightFailure {}

/// Result of one checklist item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightCheckResult {
    pub check: PreflightCheck,
    pub failures: Vec<PreflightFailure>,
}

impl PreflightCheckResult {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }

    #[must_use]
    pub fn render_line(&self) -> String {
        if self.passed() {
            format!("[PASS] {}", self.check.code())
        } else {
            let details: Vec<String> = self
                .failures
                .iter()
                .map(|failure| format!("{}: {failure}", failure.code()))
                .collect();
            format!("[FAIL] {}: {}", self.check.code(), details.join("; "))
        }
    }
}

/// Complete live-readiness checklist report. Safe to print and log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightReport {
    pub venue: LiveVenue,
    pub live_requested: bool,
    pub checks: Vec<PreflightCheckResult>,
}

impl PreflightReport {
    #[must_use]
    pub fn is_live_ready(&self) -> bool {
        self.checks.iter().all(PreflightCheckResult::passed)
    }

    pub fn failures(&self) -> impl Iterator<Item = &PreflightFailure> {
        self.checks.iter().flat_map(|check| check.failures.iter())
    }

    #[must_use]
    pub fn failure_codes(&self) -> Vec<&'static str> {
        self.failures().map(PreflightFailure::code).collect()
    }

    #[must_use]
    pub fn render(&self) -> String {
        let status = if self.is_live_ready() {
            "PASSED"
        } else {
            "NOT LIVE READY"
        };
        let mut lines = vec![format!(
            "preflight venue={} live_requested={}: {status}",
            self.venue, self.live_requested
        )];
        for check in &self.checks {
            lines.push(check.render_line());
        }
        lines.join("\n")
    }
}

impl fmt::Display for PreflightReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Inputs to the live startup preflight. All external effects are injected so
/// the checklist is testable without touching a real keychain or exchange.
pub struct PreflightInput<'a> {
    pub live_requested: bool,
    pub venue: LiveVenue,
    pub labels: &'a CredentialLabels,
    pub secret_source: &'a dyn SecretSource,
    pub scope_probe: &'a dyn TradeOnlyScopeProbe,
    pub soak_review_path: &'a Path,
    /// Persisted kill-switch state at process start. `None` means unreadable
    /// and fails closed.
    pub kill_switch: Option<&'a KillSwitch>,
}

/// Preflight result plus guarded credentials. Credentials are only released
/// through [`PreflightOutcome::authorize`] after every checklist item passes.
pub struct PreflightOutcome {
    report: PreflightReport,
    credentials: Option<VenueCredentials>,
}

impl PreflightOutcome {
    #[must_use]
    pub fn report(&self) -> &PreflightReport {
        &self.report
    }

    #[must_use]
    pub fn is_live_ready(&self) -> bool {
        self.report.is_live_ready()
    }

    /// Consume the outcome. Returns authorization only when the full checklist
    /// passed; otherwise returns the report with every refusal reason.
    pub fn authorize(self) -> Result<LiveAuthorization, PreflightReport> {
        let Self {
            report,
            credentials,
        } = self;
        match (report.is_live_ready(), credentials) {
            (true, Some(credentials)) => Ok(LiveAuthorization {
                venue: report.venue,
                credentials,
            }),
            _ => Err(report),
        }
    }
}

impl fmt::Debug for PreflightOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreflightOutcome")
            .field("report", &self.report)
            .field(
                "credentials",
                &if self.credentials.is_some() {
                    "[REDACTED]"
                } else {
                    "none"
                },
            )
            .finish()
    }
}

/// Proof that a live startup passed the full preflight. New live broker
/// methods must require this token and still refuse while the kill switch is
/// engaged.
pub struct LiveAuthorization {
    venue: LiveVenue,
    credentials: VenueCredentials,
}

impl LiveAuthorization {
    #[must_use]
    pub const fn venue(&self) -> LiveVenue {
        self.venue
    }

    #[must_use]
    pub fn credentials(&self) -> &VenueCredentials {
        &self.credentials
    }

    /// Guard a live broker submit. The process starts engaged, `--live` and
    /// preflight never clear the switch, and an audited `clear --reason` is
    /// required before this returns `Ok`.
    pub fn guard_submit(&self, kill_switch: &KillSwitch) -> Result<(), LiveSubmitReject> {
        if kill_switch.is_engaged() {
            Err(LiveSubmitReject::KillSwitchEngaged)
        } else {
            Ok(())
        }
    }
}

impl fmt::Debug for LiveAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveAuthorization")
            .field("venue", &self.venue)
            .field("credentials", &"[REDACTED]")
            .finish()
    }
}

/// Live submit refusal reasons for the guarded path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveSubmitReject {
    KillSwitchEngaged,
}

impl fmt::Display for LiveSubmitReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KillSwitchEngaged => f.write_str("live submit refused: kill switch is engaged"),
        }
    }
}

impl std::error::Error for LiveSubmitReject {}

/// Evaluate the full live startup checklist and return the report. Logs only
/// check codes, labels, and refusal reasons; secret values never enter logs.
pub fn run_live_preflight(input: &PreflightInput<'_>) -> PreflightOutcome {
    let mut checks = Vec::with_capacity(PreflightCheck::ALL.len());

    let mut flag_failures = Vec::new();
    if !input.live_requested {
        flag_failures.push(PreflightFailure::LiveFlagMissing);
    }
    checks.push(PreflightCheckResult {
        check: PreflightCheck::ExplicitLiveFlag,
        failures: flag_failures,
    });

    let mut soak_failures = Vec::new();
    match SoakReview::load(input.soak_review_path) {
        Ok(review) if review.is_passing() => {}
        Ok(_) => soak_failures.push(PreflightFailure::SoakReviewFailed),
        Err(SoakReviewLoadError::Missing) => {
            soak_failures.push(PreflightFailure::SoakReviewMissing {
                path: input.soak_review_path.display().to_string(),
            });
        }
        Err(SoakReviewLoadError::Unreadable) => {
            soak_failures.push(PreflightFailure::SoakReviewUnreadable);
        }
        Err(SoakReviewLoadError::Invalid) => {
            soak_failures.push(PreflightFailure::SoakReviewInvalid);
        }
    }
    checks.push(PreflightCheckResult {
        check: PreflightCheck::SoakReviewPassed,
        failures: soak_failures,
    });

    let mut credential_failures = Vec::new();
    let mut credentials = None;
    match load_venue_credentials(input.venue, input.labels, input.secret_source) {
        Ok(loaded) => credentials = Some(loaded),
        Err(SecretLoadError::Missing { venue, field }) => {
            credential_failures.push(PreflightFailure::CredentialsMissing { venue, field });
        }
        Err(SecretLoadError::Empty { venue, field }) => {
            credential_failures.push(PreflightFailure::CredentialsEmpty { venue, field });
        }
        Err(SecretLoadError::Unreadable { venue, field }) => {
            credential_failures.push(PreflightFailure::CredentialsUnreadable { venue, field });
        }
    }
    checks.push(PreflightCheckResult {
        check: PreflightCheck::CredentialsLoaded,
        failures: credential_failures,
    });

    let mut scope_failures = Vec::new();
    match input.scope_probe.query_key_scope(input.venue) {
        Ok(scope) => {
            if !scope.can_trade {
                scope_failures.push(PreflightFailure::KeyTradeDisabled);
            }
            if scope.can_withdraw {
                scope_failures.push(PreflightFailure::ScopeWithdrawalEnabled);
            }
            if scope.can_transfer {
                scope_failures.push(PreflightFailure::ScopeTransferEnabled);
            }
        }
        Err(ScopeProbeError::Unqueryable) => {
            scope_failures.push(PreflightFailure::ScopeUnqueryable);
        }
    }
    checks.push(PreflightCheckResult {
        check: PreflightCheck::TradeOnlyScope,
        failures: scope_failures,
    });

    let mut kill_switch_failures = Vec::new();
    match input.kill_switch {
        None => kill_switch_failures.push(PreflightFailure::KillSwitchStateUnreadable),
        Some(kill_switch) if !kill_switch.is_engaged() => {
            kill_switch_failures.push(PreflightFailure::KillSwitchNotEngagedAtStartup);
        }
        Some(_) => {}
    }
    checks.push(PreflightCheckResult {
        check: PreflightCheck::KillSwitchEngagedAtStartup,
        failures: kill_switch_failures,
    });

    let report = PreflightReport {
        venue: input.venue,
        live_requested: input.live_requested,
        checks,
    };
    for result in &report.checks {
        if let Some(failure) = result.failures.first() {
            tracing::warn!(
                venue = %report.venue,
                check = result.check.code(),
                code = failure.code(),
                "live preflight check failed"
            );
        } else {
            tracing::info!(
                venue = %report.venue,
                check = result.check.code(),
                "live preflight check passed"
            );
        }
    }
    PreflightOutcome {
        report,
        credentials,
    }
}

/// Read the kill-switch state persisted in the ledger at process start. A
/// missing database means a fresh process and returns the engaged default.
/// Unreadable ledgers return `None`, which fails preflight closed.
#[must_use]
pub fn startup_kill_switch(db_path: &Path) -> Option<KillSwitch> {
    if !db_path.exists() {
        return Some(KillSwitch::engaged_by_default());
    }
    let ledger = PaperLedger::open_read_only(db_path).ok()?;
    ledger.recover().ok().map(|recovered| recovered.kill_switch)
}

/// Run preflight with the engine's real defaults: environment/keychain secret
/// source and the fail-closed scope probe until a venue adapter plugs in.
pub fn engine_preflight(
    live_requested: bool,
    venue: LiveVenue,
    soak_review_path: &Path,
    kill_switch: Option<&KillSwitch>,
) -> PreflightOutcome {
    let labels = CredentialLabels::from_env();
    run_live_preflight(&PreflightInput {
        live_requested,
        venue,
        labels: &labels,
        secret_source: &EngineSecretSource,
        scope_probe: &UnqueryableScopeProbe,
        soak_review_path,
        kill_switch,
    })
}

/// Live mode must remain refused until a separately reviewed change enables a
/// live broker. This helper names that refusal for CLI and daemon error paths.
#[must_use]
pub fn live_routing_disabled_message() -> String {
    format!(
        "live routing is disabled: {}",
        crate::config::enforce_scaffold_mode(TradingMode::Live)
            .err()
            .unwrap_or(crate::config::ConfigError::LiveModeDisabled)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_output_parser_refuses_empty_unreadable_and_missing() {
        assert_eq!(
            parse_secret_output(Some(44), b"", 44).unwrap_err(),
            SecretReadError::Missing
        );
        assert_eq!(
            parse_secret_output(Some(0), b" \n", 44).unwrap_err(),
            SecretReadError::Empty
        );
        assert_eq!(
            parse_secret_output(Some(0), &[0xff, 0xfe], 44).unwrap_err(),
            SecretReadError::Unreadable
        );
        assert_eq!(
            parse_secret_output(Some(1), b"", 44).unwrap_err(),
            SecretReadError::Unreadable
        );
        assert_eq!(
            parse_secret_output(None, b"", 44).unwrap_err(),
            SecretReadError::Unreadable
        );
        assert_eq!(
            parse_secret_output(Some(0), b"placeholder-value\n", 44)
                .unwrap()
                .expose(),
            "placeholder-value"
        );
    }
}
