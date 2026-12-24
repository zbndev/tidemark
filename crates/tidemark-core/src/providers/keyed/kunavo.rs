//! Kunavo's prepaid wallet and monthly spending limits.
//!
//! The [balance reference](https://kunavo.com/docs/usage#balance) documents one
//! read-only request with a regular inference key. All keys share a wallet.
//! Tasks in progress can hold funds. The server already subtracts those holds
//! and rounds the available amount down, so use that field directly.
//!
//! A key, its group and its account can each have a monthly limit. Their
//! spending overlaps. Keep each limit separate from the others and from the
//! wallet. The examples below are synthetic, based on the public contract.

use super::{Auth, Method, Spec};
use crate::providers::{ProviderError, parse_rfc3339};
use serde::Deserialize;
use tidemark_types::{
    AccountId, DetailRow, DetailSection, ProviderId, Snapshot, Timestamp, Window, WindowKey,
};

pub const PROVIDER_ID: &str = "kunavo";

pub static SPEC: Spec = Spec {
    id: PROVIDER_ID,
    title: "Kunavo",
    endpoint: |_| "https://api.kunavo.com/v1/balance".to_owned(),
    method: Method::Get,
    auth: Auth::Bearer,
    headers: &[("Accept", "application/json")],
    parse: parse_for_account,
    credential_hint: "Kunavo dashboard → API keys.",
    options: &[],
};

#[derive(Deserialize)]
struct Balance {
    object: String,
    available_usd: f64,
    balance_usd: f64,
    reserved_usd: f64,
    api_key: Key,
    account: Account,
}

#[derive(Deserialize)]
struct Key {
    monthly_limit: Option<Limit>,
    group_monthly_limit: Option<Limit>,
}

#[derive(Deserialize)]
struct Account {
    monthly_cap: Option<Limit>,
}

#[derive(Deserialize)]
struct Limit {
    limit_usd: f64,
    spent_usd: f64,
    remaining_usd: f64,
    resets_at: String,
}

// The API reports up to six decimal places. Keep a final micro-dollar visible.
fn usd(amount: f64) -> String {
    format!("${amount:.6}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn row(label: &str, amount: f64) -> DetailRow {
    DetailRow {
        label: label.to_owned(),
        value: usd(amount),
    }
}

fn parse_for_account(
    body: &str,
    captured_at: Timestamp,
    account: &AccountId,
) -> Result<Snapshot, ProviderError> {
    // The envelope can also carry a key name, ID and prefix. Never include the
    // input or a deserialiser's unexpected value in a diagnostic.
    let data: Balance = serde_json::from_str(body)
        .map_err(|_| ProviderError::malformed("expected a Kunavo balance response"))?;
    if data.object != "balance" || data.available_usd < 0.0 || data.reserved_usd < 0.0 {
        return Err(ProviderError::malformed("invalid wallet response"));
    }
    let mut details = vec![DetailSection {
        title: DetailSection::BALANCE.to_owned(),
        rows: vec![
            row("Available", data.available_usd),
            row("Wallet", data.balance_usd),
            row("Reserved", data.reserved_usd),
        ],
    }];

    let mut windows = Vec::new();
    let mut remaining = Vec::new();
    for (id, label, limit) in [
        ("key-monthly", "API key", data.api_key.monthly_limit),
        (
            "group-monthly",
            "Key group",
            data.api_key.group_monthly_limit,
        ),
        ("account-monthly", "Account", data.account.monthly_cap),
    ] {
        let Some(limit) = limit else { continue };
        if limit.limit_usd < 0.0
            || limit.spent_usd < 0.0
            || limit.remaining_usd < 0.0
            || limit.remaining_usd > limit.limit_usd
        {
            return Err(ProviderError::malformed("invalid monthly limit"));
        }
        let reset = parse_rfc3339(&limit.resets_at)
            .ok_or_else(|| ProviderError::malformed("invalid monthly reset"))?;
        remaining.push(row(label, limit.remaining_usd));
        // A zero ceiling can show zero remaining but has no meaningful ratio.
        if limit.limit_usd == 0.0 {
            continue;
        }
        windows.push(Window {
            // UTC calendar months have variable length. A scope keeps its
            // history across February and March. No fixed pace is implied.
            key: WindowKey::named(id),
            title: format!("{label} monthly limit"),
            subtitle: Some(format!(
                "{} / {}",
                usd(limit.spent_usd),
                usd(limit.limit_usd)
            )),
            used_percent: (limit.spent_usd / limit.limit_usd * 100.0).clamp(0.0, 100.0),
            resets_at: Some(reset),
            length: None,
        });
    }
    if !remaining.is_empty() {
        details.push(DetailSection {
            title: "Remaining this month".to_owned(),
            rows: remaining,
        });
    }

    Ok(Snapshot {
        provider: ProviderId::new(PROVIDER_ID),
        account: account.clone(),
        captured_at,
        windows,
        details,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::keyed::Options;
    use serde_json::{Value, json};

    fn wallet() -> Value {
        json!({
            "object": "balance", "balance_usd": 12.5, "reserved_usd": 3.06,
            "available_usd": 9.44,
            "api_key": {
                "name": "private-label", "prefix": "private-prefix",
                "monthly_limit": null, "group_monthly_limit": null
            },
            "account": {"monthly_cap": null}
        })
    }

    fn cap(spent: f64, limit: f64, left: f64) -> Value {
        json!({
            "spent_usd": spent, "limit_usd": limit, "remaining_usd": left,
            "resets_at": "2027-01-01T00:00:00.000Z"
        })
    }

    fn read(body: &Value) -> Result<Snapshot, ProviderError> {
        (SPEC.parse)(
            &body.to_string(),
            Timestamp::from_unix(1_797_000_000).unwrap(),
            &AccountId::new("work"),
        )
    }

    #[test]
    fn one_bearer_get_without_options() {
        assert_eq!(
            (SPEC.endpoint)(&Options::new()),
            "https://api.kunavo.com/v1/balance"
        );
        assert_eq!(SPEC.method, Method::Get);
        assert_eq!(SPEC.auth, Auth::Bearer);
        assert!(SPEC.options.is_empty());
        assert!(super::super::CATALOG.iter().any(|s| s.id == PROVIDER_ID));
    }

    #[test]
    fn the_card_uses_available_funds_before_any_limits() {
        let snapshot = read(&wallet()).unwrap();
        assert_eq!(snapshot.provider.as_str(), PROVIDER_ID);
        assert_eq!(snapshot.account.as_str(), "work");
        assert!(snapshot.windows.is_empty());
        assert_eq!(snapshot.details.len(), 1);
        let balance = &snapshot.details[0];
        assert_eq!(balance.title, DetailSection::BALANCE);
        assert_eq!(balance.rows[0].value, "$9.44");
        assert_eq!(balance.rows[1].value, "$12.5");
        assert_eq!(balance.rows[2].value, "$3.06");
        assert!(
            !serde_json::to_string(&snapshot)
                .unwrap()
                .contains("private-")
        );
    }

    #[test]
    fn uses_the_servers_rounded_available_amount() {
        let mut body = wallet();
        body["balance_usd"] = json!(0.000002);
        body["reserved_usd"] = json!(0);
        body["available_usd"] = json!(0.000001);
        let snapshot = read(&body).unwrap();
        assert_eq!(snapshot.details[0].rows[0].value, "$0.000001");
    }

    #[test]
    fn scopes_keep_distinct_histories_and_a_lowered_limit_stops_at_100_percent() {
        let mut body = wallet();
        body["api_key"]["monthly_limit"] = cap(12.25, 50.0, 37.75);
        body["api_key"]["group_monthly_limit"] = cap(62.0, 60.0, 0.0);
        body["account"]["monthly_cap"] = cap(80.0, 200.0, 120.0);
        let snapshot = read(&body).unwrap();
        assert_eq!(snapshot.windows.len(), 3);
        let key = &snapshot.windows[0];
        assert_eq!(key.key.as_str(), "key-monthly");
        assert_eq!(key.subtitle.as_deref(), Some("$12.25 / $50"));
        assert!((key.used_percent - 24.5).abs() < 1e-9);
        assert_eq!(
            key.resets_at,
            Some(Timestamp::from_unix(1_798_761_600).unwrap())
        );
        assert!(key.length.is_none());
        assert_eq!(snapshot.windows[1].key.as_str(), "group-monthly");
        assert_eq!(snapshot.windows[1].used_percent, 100.0);
        assert_eq!(snapshot.details[1].rows[1].value, "$0");
        assert_eq!(snapshot.windows[2].key.as_str(), "account-monthly");
        assert_eq!(snapshot.details[1].rows[2].value, "$120");
        body["api_key"]["monthly_limit"] = Value::Null;
        assert_eq!(read(&body).unwrap().windows[0].key, snapshot.windows[1].key);
    }

    #[test]
    fn zero_ceiling_has_an_amount_but_no_percentage() {
        let mut body = wallet();
        body["api_key"]["monthly_limit"] = cap(0.0, 0.0, 0.0);
        let snapshot = read(&body).unwrap();
        assert!(snapshot.windows.is_empty());
        assert_eq!(snapshot.details[1].rows[0].value, "$0");
    }

    #[test]
    fn rejects_bad_wallet_or_limit_without_printing_private_data() {
        let mut body = wallet();
        body["api_key"]["monthly_limit"] = cap(1.0, 2.0, 1.0);
        for path in [
            "/available_usd",
            "/api_key/monthly_limit/resets_at",
            "/api_key/monthly_limit/spent_usd",
            "/object",
        ] {
            let mut bad = body.clone();
            *bad.pointer_mut(path).unwrap() = json!("private-value");
            let error = read(&bad).unwrap_err();
            assert!(!error.to_string().contains("private-"));
        }
        body["api_key"]["group_monthly_limit"] = cap(1.0, 2.0, -1.0);
        assert!(read(&body).is_err());
        assert!(read(&json!({"error": {"message": "expired"}})).is_err());
    }
}
