//! What the account behind a model has left: plan windows and their reset
//! times (a Claude subscription), or the credit on an API account (DeepSeek,
//! OpenRouter). One module knows every endpoint, so a provider that grows one
//! is a single arm here and nothing else in shroom changes.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// A rate-limit window: how much of it is used, and when it resets.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// "5 hour", "week", "week · opus"…
    pub name: String,
    /// Percent, 0-100.
    pub used: f64,
    /// Unix ms, when the provider says.
    pub resets: Option<u64>,
}

/// Everything an account can say about itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    /// Provider key, e.g. "anthropic".
    pub provider: String,
    /// Plan name, when the provider names one ("max").
    pub plan: Option<String>,
    pub windows: Vec<Window>,
    /// Whatever is left to spend, already worded ("$74.20 left of $100.00").
    pub credit: Option<String>,
    /// Anything else worth a line (an unavailable account, a key's own cap).
    pub note: Option<String>,
}

impl Usage {
    /// Rows for the usage card: each window's usage on its own line, with any
    /// reset time on a compact indented sub-line underneath so the card stays
    /// narrow and easy to scan.
    pub fn lines(&self) -> Vec<String> {
        let now = now_ms();
        let mut out = Vec::with_capacity(self.windows.len() * 2 + 2);
        for window in &self.windows {
            out.push(format!("{} · {:.0}% used", window.name, window.used));
            match window.resets {
                Some(at) if at > now => out.push(format!(
                    "  resets in {} · {}",
                    words(at - now),
                    local_datetime(at, now)
                )),
                Some(_) => out.push("  resets now".into()),
                None => {}
            }
        }
        if let Some(credit) = &self.credit {
            out.push(credit.clone());
        }
        if let Some(note) = &self.note {
            out.push(note.clone());
        }
        out
    }

    /// The headline: the closest reset, or the credit.
    pub fn headline(&self) -> String {
        let now = now_ms();
        let soonest = self
            .windows
            .iter()
            .filter_map(|window| window.resets)
            .filter(|at| *at > now)
            .min();
        if let Some(at) = soonest {
            let window = self
                .windows
                .iter()
                .find(|window| window.resets == Some(at))
                .map(|window| format!("{} at {:.0}%", window.name, window.used))
                .unwrap_or_default();
            return format!(
                "{window} · resets in {} · {}",
                words(at - now),
                local_datetime(at, now)
            );
        }
        self.lines()
            .first()
            .cloned()
            .unwrap_or_else(|| "nothing to report".into())
    }
}

/// Ask the provider behind `provider` what is left. `key` is its API key when
/// the account is a paid API one; a Claude subscription uses its OAuth token.
pub async fn fetch(provider: &str, key: Option<&str>) -> Result<Usage, String> {
    fetch_at(provider, key, None).await
}

/// As [`fetch`], with the base URL overridden (tests, a self-hosted gateway).
pub async fn fetch_at(
    provider: &str,
    key: Option<&str>,
    base: Option<&str>,
) -> Result<Usage, String> {
    match provider {
        "anthropic" if crate::claude::active() => {
            let token = crate::claude::token().await?;
            let base = base.unwrap_or("https://api.anthropic.com");
            let body = get(
                &format!("{base}/api/oauth/usage"),
                Some(&token),
                &[
                    ("anthropic-version", "2023-06-01"),
                    ("anthropic-beta", "oauth-2025-04-20"),
                ],
            )
            .await?;
            Ok(parse_subscription(&body))
        }
        "anthropic" => {
            Err("an Anthropic API key has no usage endpoint; the subscription does".into())
        }
        "deepseek" => {
            let key = key.ok_or("no DEEPSEEK_API_KEY to read the balance with")?;
            let base = base.unwrap_or("https://api.deepseek.com");
            let body = get(&format!("{base}/user/balance"), Some(key), &[]).await?;
            parse_deepseek(&body)
        }
        "openrouter" => {
            let key = key.ok_or("no OPENROUTER_API_KEY to read the credits with")?;
            let base = base.unwrap_or("https://openrouter.ai/api/v1");
            let body = get(&format!("{base}/credits"), Some(key), &[]).await?;
            Ok(parse_openrouter(&body))
        }
        // agy owns the Gemini login: its quota listener answers while a session
        // is open. Reuse any already-open lane before spawning a throwaway one.
        crate::agy::PROVIDER => {
            if let Some(pid) = crate::agy::any_pid()
                && let Ok(buckets) = crate::agy::quota_summary(pid).await
            {
                return Ok(crate::agy::plan_usage(&buckets));
            }
            let cwd = std::env::temp_dir().join("shroom-agy-quota");
            std::fs::create_dir_all(&cwd).map_err(|err| err.to_string())?;
            let tools = crate::agy::js_tools(
                "Quota read: no program runs.",
                serde_json::json!({"type": "object"}),
            );
            let handler = std::sync::Arc::new(crate::agy::NoTools);
            let lane = crate::agy::open_lane(&cwd, crate::agy::PROVIDER_MODEL, tools, handler)
                .await
                .map_err(|err| err.message)?;
            let buckets = crate::agy::quota_summary(lane.pid()).await?;
            Ok(crate::agy::plan_usage(&buckets))
        }
        other => Err(format!("no usage endpoint for {other} yet")),
    }
}

async fn get(url: &str, bearer: Option<&str>, headers: &[(&str, &str)]) -> Result<Value, String> {
    crate::tls();
    let mut request = reqwest::Client::new()
        .get(url)
        .header("accept", "application/json")
        .timeout(std::time::Duration::from_secs(20));
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.map_err(|err| err.to_string())?;
    let status = response.status();
    let text = response.text().await.map_err(|err| err.to_string())?;
    if !status.is_success() {
        return Err(format!("{status}: {}", crate::first_line(&text)));
    }
    serde_json::from_str(&text).map_err(|err| format!("odd usage reply: {err}"))
}

/// The subscription's windows. The endpoint answers either under `rate_limits`
/// (the shape the CLI's own `get_usage` tool reports) or at the top level.
fn parse_subscription(body: &Value) -> Usage {
    let limits = body.get("rate_limits").unwrap_or(body);
    let mut windows = Vec::new();
    for (key, name) in [
        ("five_hour", "5 hour"),
        ("seven_day", "week"),
        ("seven_day_oauth_apps", "week · apps"),
        ("seven_day_opus", "week · opus"),
        ("seven_day_sonnet", "week · sonnet"),
        ("seven_day_overage_included", "week · overage"),
    ] {
        let Some(window) = limits.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(used) = window.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        windows.push(Window {
            name: name.into(),
            used,
            resets: window
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(time),
        });
    }
    if let Some(scoped) = limits.get("model_scoped").and_then(Value::as_array) {
        for window in scoped {
            let name = window
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or("model");
            let Some(used) = window.get("utilization").and_then(Value::as_f64) else {
                continue;
            };
            windows.push(Window {
                name: format!("week · {name}"),
                used,
                resets: window
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(time),
            });
        }
    }
    Usage {
        provider: "anthropic".into(),
        plan: body
            .get("subscription_type")
            .and_then(Value::as_str)
            .map(String::from),
        windows,
        credit: None,
        note: None,
    }
}

fn parse_deepseek(body: &Value) -> Result<Usage, String> {
    let info = body
        .get("balance_infos")
        .and_then(Value::as_array)
        .and_then(|infos| infos.first());
    let available = body
        .get("is_available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let credit = info.and_then(|info| {
        let total = info.get("total_balance").and_then(Value::as_str)?;
        let currency = info.get("currency").and_then(Value::as_str).unwrap_or("");
        let symbol = match currency {
            "CNY" => "¥",
            "USD" => "$",
            _ => "",
        };
        let granted = info
            .get("granted_balance")
            .and_then(Value::as_str)
            .unwrap_or("0");
        Some(format!("{symbol}{total} left ({granted} granted)"))
    });
    Ok(Usage {
        provider: "deepseek".into(),
        plan: None,
        windows: Vec::new(),
        credit,
        note: (!available).then(|| "the balance is empty: calls will fail".into()),
    })
}

fn parse_openrouter(body: &Value) -> Usage {
    let data = body.get("data").unwrap_or(body);
    let total = data.get("total_credits").and_then(Value::as_f64);
    let used = data.get("total_usage").and_then(Value::as_f64);
    let credit = match (total, used) {
        (Some(total), Some(used)) => Some(format!(
            "${:.2} left of ${:.2} bought · ${:.2} used",
            (total - used).max(0.0),
            total,
            used
        )),
        (Some(total), None) => Some(format!("${total:.2} bought")),
        _ => None,
    };
    Usage {
        provider: "openrouter".into(),
        plan: None,
        windows: Vec::new(),
        credit,
        note: None,
    }
}

/// ISO 8601 (RFC 3339) to unix ms: `2025-01-31T14:03:00.123+00:00`.
pub fn time(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ' {
        return None;
    }
    let number =
        |at: usize, len: usize| -> Option<i64> { text.get(at..at + len)?.parse::<i64>().ok() };
    let year = number(0, 4)?;
    let month = number(5, 2)?;
    let day = number(8, 2)?;
    let hour = number(11, 2)?;
    let minute = number(14, 2)?;
    let second = number(17, 2)?;
    // Days since the epoch, by the civil-from-days algorithm (Howard Hinnant).
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    // An offset, when the string carries one.
    let rest = &text[19..];
    let offset = rest.find(['+', '-']).map(|at| &rest[at..]);
    if let Some(offset) = offset
        && offset.len() >= 6
        && let (Ok(hours), Ok(minutes)) = (offset[1..3].parse::<i64>(), offset[4..6].parse::<i64>())
    {
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        secs -= sign * (hours * 3_600 + minutes * 60);
    }
    u64::try_from(secs).ok().map(|secs| secs * 1_000)
}

/// "2h 14m", "3 days", "now": a span, rounded the way a person would.
pub fn words(ms: u64) -> String {
    let secs = ms / 1_000;
    let minutes = secs / 60;
    if minutes < 1 {
        return "under a minute".into();
    }
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    if hours < 24 {
        let rest = minutes % 60;
        return if rest == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {rest}m")
        };
    }
    let days = hours / 24;
    format!("{days} days")
}

/// Readable local date and time for a unix-ms instant:
/// `Thu, Dec 10 at 05:18` (includes the year when it differs from `now`).
pub fn local_datetime(ms: u64, now: u64) -> String {
    #[cfg(unix)]
    {
        let to_tm = |t: u64| -> Option<libc::tm> {
            let secs = (t / 1_000) as libc::time_t;
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
            (!ptr.is_null()).then_some(tm)
        };
        if let Some(tm) = to_tm(ms) {
            let year = tm.tm_year + 1900;
            let now_year = to_tm(now).map_or(year, |t| t.tm_year + 1900);
            return format_readable(
                tm.tm_wday as usize,
                year as i64,
                (tm.tm_mon + 1) as u64,
                tm.tm_mday as u64,
                tm.tm_hour as i64,
                tm.tm_min as i64,
                year != now_year,
            );
        }
    }
    format!("{} UTC", utc_datetime(ms, now))
}

/// Civil UTC date and time for a unix-ms instant: `Fri, Jan 31 at 14:03`.
fn utc_datetime(ms: u64, now: u64) -> String {
    let split = |t: u64| {
        let secs = (t / 1_000) as i64;
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let hour = sod / 3_600;
        let minute = (sod % 3_600) / 60;
        // 1970-01-01 was Thursday (4 with Sunday = 0).
        let wday = (days + 4).rem_euclid(7) as usize;
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + i64::from(month <= 2);
        (wday, year, month, day, hour, minute)
    };
    let (wday, year, month, day, hour, minute) = split(ms);
    let (_, now_year, _, _, _, _) = split(now);
    format_readable(wday, year, month, day, hour, minute, year != now_year)
}

fn format_readable(
    wday: usize,
    year: i64,
    month: u64,
    day: u64,
    hour: i64,
    minute: i64,
    show_year: bool,
) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let day_name = DAYS.get(wday).copied().unwrap_or("?");
    let mon_name = MONTHS
        .get(month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("?");
    if show_year {
        format!("{day_name}, {mon_name} {day}, {year} at {hour:02}:{minute:02}")
    } else {
        format!("{day_name}, {mon_name} {day} at {hour:02}:{minute:02}")
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso_times_become_unix_ms() {
        assert_eq!(time("2025-01-31T14:03:00Z"), Some(1_738_332_180_000));
        assert_eq!(time("2025-01-31T14:03:00.123Z"), Some(1_738_332_180_000));
        // An offset counts too: the same instant, written as +02:00.
        assert_eq!(time("2025-01-31T16:03:00+02:00"), Some(1_738_332_180_000));
        assert_eq!(time("2026-03-01T00:00:00Z"), Some(1_772_323_200_000));
        assert_eq!(time("not a time"), None);
        assert_eq!(time("2025-13"), None);
    }

    #[test]
    fn spans_are_worded_like_a_person() {
        assert_eq!(words(30_000), "under a minute");
        assert_eq!(words(14 * 60_000), "14m");
        assert_eq!(words(2 * 3_600_000 + 14 * 60_000), "2h 14m");
        assert_eq!(words(3 * 3_600_000), "3h");
        assert_eq!(words(3 * 86_400_000 + 5 * 3_600_000), "3 days");
    }

    #[test]
    fn reset_lines_and_headline_include_precise_date_and_time() {
        assert_eq!(
            utc_datetime(1_738_332_180_000, 1_738_000_000_000),
            "Fri, Jan 31 at 14:03"
        );
        assert_eq!(
            utc_datetime(1_772_323_200_000, 1_738_000_000_000),
            "Sun, Mar 1, 2026 at 00:00"
        );
        let now = now_ms();
        let future = now + 2 * 3_600_000 + 15 * 60_000;
        let expected_at = local_datetime(future, now);
        assert!(
            expected_at.contains(" at ") && expected_at.contains(':'),
            "readable date/time shape: {expected_at}"
        );
        let usage = Usage {
            provider: "google".into(),
            plan: None,
            windows: vec![Window {
                name: "5 hour".into(),
                used: 42.0,
                resets: Some(future),
            }],
            credit: None,
            note: None,
        };
        let lines = usage.lines();
        assert_eq!(
            lines.len(),
            2,
            "window and reset split into two rows: {lines:?}"
        );
        assert_eq!(lines[0], "5 hour · 42% used");
        assert!(
            lines[1].starts_with("  resets in ") && lines[1].contains(&expected_at),
            "sub-line includes exact date and time: {:?}",
            lines[1]
        );
        let head = usage.headline();
        assert!(
            head.contains("resets in ") && head.contains(&expected_at),
            "headline includes exact date and time: {head}"
        );
    }

    #[test]
    fn a_subscription_reports_its_windows_and_when_they_reset() {
        // The shape the CLI's own usage tool reports.
        let body = json!({
            "subscription_type": "max",
            "rate_limits": {
                "five_hour": {"utilization": 46.5, "resets_at": "2025-01-31T14:03:00Z"},
                "seven_day": {"utilization": 71.0, "resets_at": "2026-03-01T00:00:00Z"},
                "seven_day_opus": null,
                "model_scoped": [{"display_name": "Fable", "utilization": 12.0, "resets_at": null}]
            }
        });
        let usage = parse_subscription(&body);
        assert_eq!(usage.plan.as_deref(), Some("max"));
        let names: Vec<&str> = usage.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(
            names,
            ["5 hour", "week", "week · Fable"],
            "nulls are not rows"
        );
        assert_eq!(usage.windows[0].used, 46.5);
        assert_eq!(usage.windows[0].resets, Some(1_738_332_180_000));
        assert_eq!(usage.windows[2].resets, None);

        // The same windows at the top level parse too.
        let flat = json!({"five_hour": {"utilization": 10.0, "resets_at": "2025-01-31T14:03:00Z"}});
        let usage = parse_subscription(&flat);
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].used, 10.0);
    }

    #[test]
    fn an_api_account_reports_its_credit() {
        let balance = json!({
            "is_available": true,
            "balance_infos": [{"currency": "CNY", "total_balance": "110.00",
                               "granted_balance": "10.00", "topped_up_balance": "100.00"}]
        });
        let usage = parse_deepseek(&balance).unwrap();
        assert_eq!(
            usage.credit.as_deref(),
            Some("¥110.00 left (10.00 granted)")
        );
        assert_eq!(usage.note, None);

        let empty = json!({"is_available": false, "balance_infos": []});
        let usage = parse_deepseek(&empty).unwrap();
        assert_eq!(usage.credit, None);
        assert!(usage.note.unwrap().contains("empty"));

        let credits = json!({"data": {"total_credits": 100.0, "total_usage": 25.5}});
        let usage = parse_openrouter(&credits);
        assert_eq!(
            usage.credit.as_deref(),
            Some("$74.50 left of $100.00 bought · $25.50 used")
        );
    }

    #[tokio::test]
    async fn a_provider_without_an_endpoint_says_so() {
        let err = fetch_at("moonshot", None, None).await.unwrap_err();
        assert!(err.contains("no usage endpoint for moonshot"), "{err}");
    }
}
