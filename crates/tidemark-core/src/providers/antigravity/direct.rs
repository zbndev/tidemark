//! Direct Cloud Code quota for a Tidemark-owned OAuth session.
//!
//! Prefer the grouped quota summary the local `agy` server uses. Cloud Code can return
//! HTTP 200 with only the Claude/GPT pool (#118); in that case ask the alternate Google
//! host for the missing shared Gemini pool, keeping the production readings intact.
//! Per-model endpoints cannot substitute for the grouped summary: they do not establish
//! which models share a pool or report all its cadences.
//!
//! The summary needs a project: asked without it, the server can answer
//! `403 SUBSCRIPTION_REQUIRED` even for an account it would otherwise serve.

use tidemark_types::{AccountId, Snapshot, Timestamp};

use crate::providers::ProviderError;

use super::{PROVIDER_ID, SummaryScope, oauth, parse_summary};

/// Fetches the quota summary using the OAuth access token and the account's project.
pub async fn fetch(
    client: &reqwest::Client,
    endpoint: &str,
    access_token: &str,
    project_id: Option<&str>,
    account: &AccountId,
) -> Result<Snapshot, ProviderError> {
    let alternate = (endpoint.trim_end_matches('/') == oauth::API_ENDPOINTS[0])
        .then_some(oauth::API_ENDPOINTS[1]);
    fetch_at(
        client,
        endpoint,
        alternate,
        access_token,
        project_id,
        account,
    )
    .await
}

async fn fetch_at(
    client: &reqwest::Client,
    endpoint: &str,
    alternate: Option<&str>,
    access_token: &str,
    project_id: Option<&str>,
    account: &AccountId,
) -> Result<Snapshot, ProviderError> {
    let body = request_summary(client, endpoint, access_token, project_id).await?;
    let mut summary = parse_summary(&body, SummaryScope::All)?;
    if let Some(alternate) = alternate
        && !summary
            .windows
            .iter()
            .any(|window| window.key.as_str().starts_with("gemini/"))
        && let Ok(body) = request_summary(client, alternate, access_token, project_id).await
        && let Ok(gemini) = parse_summary(&body, SummaryScope::SharedGemini)
    {
        summary.windows.extend(gemini.windows);
        summary.models.extend(gemini.models);
    }
    // User status is a local-server RPC; an OAuth token is its own proof of login.
    Ok(summary.snapshot(None, Timestamp::now(), account))
}

async fn request_summary(
    client: &reqwest::Client,
    endpoint: &str,
    access_token: &str,
    project_id: Option<&str>,
) -> Result<String, ProviderError> {
    let url = format!(
        "{}/v1internal:retrieveUserQuotaSummary",
        endpoint.trim_end_matches('/')
    );
    let payload = match project_id {
        Some(project_id) => serde_json::json!({ "project": project_id }),
        // Not `{"project": ""}`: a blank project is a value the server would validate,
        // while an absent one is the question we mean to ask.
        None => serde_json::json!({}),
    };
    let response = client
        .post(&url)
        .bearer_auth(access_token)
        .header(reqwest::header::USER_AGENT, oauth::cloud_code_user_agent())
        .json(&payload)
        .send()
        .await
        .map_err(ProviderError::Transport)?;
    let sent_body = payload.to_string();
    crate::providers::read_body(
        PROVIDER_ID,
        crate::debug::Sent {
            method: "POST",
            url: &url,
            body: Some(&sent_body),
        },
        response,
        &[access_token],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    const RECORDED: &str = include_str!("../../../tests/fixtures/antigravity-quota-summary.json");
    const THIRD_PARTY_ONLY: &str = r#"{"groups":[{"buckets":[
        {"bucketId":"3p-weekly","displayName":"Weekly Limit Remaining","window":"weekly","remainingFraction":1},
        {"bucketId":"3p-5h","displayName":"Five Hour Limit Remaining","window":"5h","remainingFraction":1}
    ],"displayName":"Claude and GPT models",
    "description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5"}]}"#;

    /// Captures one request and returns the specified HTTP response.
    fn one_request_server(
        status: u16,
        response_body: &'static str,
    ) -> (String, mpsc::Receiver<String>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let address = listener.local_addr().expect("listener address");
        let (request_tx, request_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("request accepted");
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header read");
                if line == "\r\n" {
                    request.push_str(&line);
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().expect("content length");
                }
                request.push_str(&line);
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).expect("body read");
            request.push_str(&String::from_utf8(body).expect("request body is text"));
            drop(reader);
            request_tx.send(request).expect("request captured");
            write!(
                stream,
                "HTTP/1.1 {status} Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .expect("response written");
        });
        (format!("http://{address}"), request_rx, server)
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn direct_quota_requests_announce_hub_compatibility_and_tidemark() {
        let (base, requests, server) = one_request_server(
            200,
            r#"{"groups":[{"displayName":"Claude and GPT models","buckets":[{"bucketId":"3p-weekly","window":"weekly","remainingFraction":0.5}]}]}"#,
        );
        let client = crate::providers::http::client().expect("client");
        let account = AccountId::new("second");
        let snapshot = block_on(fetch(&client, &base, "token", Some("project-1"), &account))
            .expect("quota fetched");
        assert_eq!(snapshot.account, account);
        assert_eq!(snapshot.windows[0].used_percent, 50.0);

        let request = requests.recv().expect("request captured");
        server.join().expect("server stopped");
        let agent = request
            .lines()
            .find(|line| line.starts_with("user-agent:"))
            .expect("product identified");
        assert!(agent.starts_with("user-agent: Tidemark/"), "{agent}");
        assert!(
            agent.contains("(compatible; antigravity/hub/2.24.0 "),
            "Cloud Code otherwise rejects this client: {agent}"
        );
    }

    #[test]
    fn a_login_without_a_project_asks_without_one() {
        let (base, requests, server) = one_request_server(200, RECORDED);
        let client = crate::providers::http::client().expect("client");
        block_on(fetch(&client, &base, "token", None, &AccountId::default()))
            .expect("quota fetched");

        let request = requests.recv().expect("request captured");
        assert!(
            request.ends_with("\r\n\r\n{}"),
            "an absent project sends an empty body: {request}"
        );
        server.join().expect("server stopped");
    }

    #[test]
    fn direct_fetch_sends_the_project_and_owned_bearer_token() {
        let (base, requests, server) = one_request_server(200, RECORDED);
        let client = crate::providers::http::client().expect("client");
        let snapshot = block_on(fetch(
            &client,
            &base,
            "owned-access",
            Some("project-1"),
            &AccountId::default(),
        ))
        .expect("quota fetch succeeds");

        assert_eq!(snapshot.provider.as_str(), "antigravity");
        let request = requests.recv().expect("request captured");
        assert!(
            request.starts_with("POST /v1internal:retrieveUserQuotaSummary "),
            "{request}"
        );
        assert!(
            request.contains("authorization: Bearer owned-access"),
            "{request}"
        );
        assert!(request.contains(r#""project":"project-1""#), "{request}");
        server.join().expect("server stopped");
    }

    #[test]
    fn claude_and_gpt_share_one_window_keyed_like_the_local_source() {
        // The bug this module was rewritten for: one shared limit must be one bar, under
        // the key the local `agy` source files it under, so switching sources keeps history.
        let (base, _requests, server) = one_request_server(200, RECORDED);
        let client = crate::providers::http::client().expect("client");
        let snapshot = block_on(fetch(
            &client,
            &base,
            "token",
            Some("project-1"),
            &AccountId::default(),
        ))
        .expect("recorded summary parses");
        server.join().expect("server stopped");

        let mut windows: Vec<(&str, &str)> = snapshot
            .windows
            .iter()
            .map(|window| (window.key.as_str(), window.title.as_str()))
            .collect();
        windows.sort_unstable();
        assert_eq!(
            windows,
            [
                ("3p/w604800", "Claude and GPT models · 7 days"),
                ("gemini/w604800", "Gemini Models · 7 days"),
            ]
        );
        let models = snapshot
            .details
            .iter()
            .find(|section| section.title == "Models")
            .expect("which models each bar covers");
        assert!(
            models
                .rows
                .iter()
                .any(|row| row.label == "Claude and GPT models"
                    && row.value == "Claude Opus, Claude Sonnet, GPT-OSS")
        );
    }

    #[test]
    fn a_partial_summary_recovers_the_shared_gemini_pool_without_replacing_third_party() {
        let (base, _primary_requests, primary) = one_request_server(200, THIRD_PARTY_ONLY);
        let (alternate, requests, secondary) = one_request_server(
            200,
            r#"{"groups":[
                {"displayName":"Gemini Models","description":"Models within this group: Gemini Flash",
                 "buckets":[
                    {"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.75},
                    {"bucketId":"gemini-5h","window":"5h","remainingFraction":0.5,"resetTime":"2026-12-22T18:00:00Z"}
                 ]},
                {"displayName":"Claude and GPT models","description":"Models within this group: Other models",
                 "buckets":[{"bucketId":"3p-5h","window":"5h","remainingFraction":0.5}]}
            ]}"#,
        );
        let expected_reset = Timestamp::from_unix(1_797_962_400).expect("known reset");
        let client = crate::providers::http::client().expect("client");
        let snapshot = block_on(fetch_at(
            &client,
            &base,
            Some(&alternate),
            "owned-access",
            Some("aicode-consumers"),
            &AccountId::default(),
        ))
        .expect("partial summary supplemented");
        let request = requests.try_recv().expect("fallback request");
        primary.join().expect("primary stopped");
        secondary.join().expect("secondary stopped");
        assert!(request.starts_with("POST /v1internal:retrieveUserQuotaSummary "));
        assert!(request.contains("authorization: Bearer owned-access"));
        assert!(request.ends_with(r#"{"project":"aicode-consumers"}"#));
        let windows: Vec<_> = snapshot
            .windows
            .iter()
            .map(|w| (w.key.as_str(), w.used_percent, w.resets_at))
            .collect();
        assert_eq!(
            windows,
            [
                ("3p/w604800", 0.0, None),
                ("3p/w18000", 0.0, None),
                ("gemini/w604800", 25.0, None),
                ("gemini/w18000", 50.0, Some(expected_reset)),
            ]
        );
        let models = &snapshot.details[0].rows;
        assert_eq!(models[0].value, "Claude Opus 5.5, Claude Sonnet 5.5");
        assert_eq!(models[1].value, "Gemini Flash");
    }

    #[test]
    fn an_unavailable_or_still_partial_alternate_keeps_the_primary_reading() {
        for (status, response) in [(503, "{}"), (200, THIRD_PARTY_ONLY)] {
            let (base, _primary_requests, primary) = one_request_server(200, THIRD_PARTY_ONLY);
            let (alternate, requests, secondary) = one_request_server(status, response);
            let client = crate::providers::http::client().expect("client");
            let snapshot = block_on(fetch_at(
                &client,
                &base,
                Some(&alternate),
                "owned-access",
                Some("aicode-consumers"),
                &AccountId::default(),
            ))
            .expect("the third-party readings remain usable");
            requests.try_recv().expect("fallback was attempted");
            primary.join().expect("primary stopped");
            secondary.join().expect("secondary stopped");
            let windows: Vec<_> = snapshot
                .windows
                .iter()
                .map(|w| (w.key.as_str(), w.used_percent, w.resets_at))
                .collect();
            assert_eq!(
                windows,
                [("3p/w604800", 0.0, None), ("3p/w18000", 0.0, None)]
            );
        }
    }
}
