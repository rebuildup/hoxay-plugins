//! Shared timestamp helper — `new Date().toISOString()` equivalent.

/// RFC3339 with millisecond precision and `Z` suffix, matching
/// `Date.prototype.toISOString()`.
pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
