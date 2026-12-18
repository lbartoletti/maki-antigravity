use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use maki_agent::tools::ToolRegistry;
use maki_lua::test_support::runtime;
use maki_lua::{PluginHost, PluginPermissions, set_allowed_private_hosts};
use maki_providers::{AgentError, Model, RequestOptions, Timeouts, UsageLimit, plugin};
use maki_storage::StateDir;
use maki_storage::auth::save_plugin_auth;
use serde_json::{Value, json};

const PLUGIN_NAME: &str = "maki-antigravity";
const SLUG: &str = "antigravity";
const DISPLAY_NAME: &str = "Antigravity";
const NET_HOSTS: [&str; 3] = [
    "127.0.0.1",
    "oauth2.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
];
const UPSTREAM_API_URL: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:";
const UPSTREAM_PROXY_URL: &str = "http://127.0.0.1:51123";
const API_PATH: &str = "/v1internal:";
const QUOTA_STATUS: u16 = 429;
const QUOTA_REACHED_MESSAGE: &str = "Individual quota reached. Resets in 3h.";
const QUOTA_USED_UP_MESSAGE: &str =
    "Antigravity quota for this model is used up, it resets in 3h. Pick another model with /model.";
const ACCESS: &str = "access-token";
const PROJECT: &str = "project-1";
const PLAN: &str = "Google AI Pro";
const PROJECT_HEADER: &str = "x-antigravity-project";
const FAR_FUTURE_S: u64 = 4102444800;
const WEEKLY_RESET_RFC3339: &str = "2026-12-20T03:39:16Z";
const WEEKLY_RESET_MS: u64 = 1_797_737_956_000;
const FIVE_HOUR_RESET_RFC3339: &str = "2026-12-13T15:10:13Z";
const FIVE_HOUR_RESET_MS: u64 = 1_797_174_613_000;

struct RecordedRequest {
    path: String,
    authorization: Option<String>,
    user_agent: Option<String>,
    body: Value,
}

fn spawn_fake_cloudcode<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
where
    F: Fn(&str) -> (u16, Value) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    set_allowed_private_hosts(&[format!("127.0.0.1:{port}")]);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            let mut content_length = 0usize;
            let mut authorization = None;
            let mut user_agent = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(':') {
                    let value = value.trim();
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        authorization = Some(value.to_owned());
                    } else if name.eq_ignore_ascii_case("user-agent") {
                        user_agent = Some(value.to_owned());
                    }
                }
            }
            let mut body_bytes = vec![0u8; content_length];
            reader.read_exact(&mut body_bytes).unwrap();
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let (status, response_json) = handler(&path);
            recorded_bg.lock().unwrap().push(RecordedRequest {
                path,
                authorization,
                user_agent,
                body,
            });
            let payload = serde_json::to_vec(&response_json).unwrap();
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(&payload).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}/v1internal:"), recorded)
}

fn prepare_package_with_urls(root: &Path, api_url: &str, proxy_url: Option<&str>) -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let pkg_dir = root.join("package");
    std::fs::create_dir_all(pkg_dir.join("plugin")).unwrap();
    std::fs::create_dir_all(pkg_dir.join("proxy")).unwrap();
    std::fs::copy(
        manifest_dir.join("plugin.toml"),
        pkg_dir.join("plugin.toml"),
    )
    .unwrap();
    std::fs::copy(
        manifest_dir.join("proxy/antigravity_proxy.py"),
        pkg_dir.join("proxy/antigravity_proxy.py"),
    )
    .unwrap();
    let lua = std::fs::read_to_string(manifest_dir.join("plugin/maki_antigravity.lua")).unwrap();
    assert!(lua.contains(UPSTREAM_API_URL));
    assert!(lua.contains(UPSTREAM_PROXY_URL));
    std::fs::write(
        pkg_dir.join("plugin/maki_antigravity.lua"),
        lua.replace(UPSTREAM_API_URL, api_url)
            .replace(UPSTREAM_PROXY_URL, proxy_url.unwrap_or(UPSTREAM_PROXY_URL)),
    )
    .unwrap();
    pkg_dir
}

/// The provider registry and the environment are global, so every test leans
/// on nextest running it in a process of its own.
fn plugin_host_with_urls(api_url: Option<&str>, proxy_url: Option<&str>) -> PluginHost {
    let dir = std::env::temp_dir().join(format!("maki-antigravity-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for var in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        unsafe { std::env::set_var(var, &dir) };
    }
    let package_dir = match api_url {
        Some(url) => prepare_package_with_urls(&dir, url, proxy_url),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf(),
    };
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    let mut permissions = PluginPermissions::from_approved(["net", "run"]);
    permissions.set_net_hosts(Some(NET_HOSTS.map(String::from).into()));
    host.load_package(PLUGIN_NAME, &package_dir, permissions, Default::default())
        .unwrap();
    plugin::commit_load();
    host
}

fn plugin_host_with_api_url(api_url: Option<&str>) -> PluginHost {
    plugin_host_with_urls(api_url, None)
}

fn plugin_host() -> PluginHost {
    plugin_host_with_api_url(None)
}

fn save_cached_creds(creds: Value) {
    save_plugin_auth(
        &StateDir::resolve().unwrap(),
        SLUG,
        creds.as_object().unwrap(),
    )
    .unwrap();
}

#[test]
fn registers_a_login_provider() {
    let _host = plugin_host();
    assert!(plugin::auth_providers().contains(&(SLUG.to_owned(), DISPLAY_NAME.to_owned())));
}

#[test]
fn a_cached_token_becomes_the_bearer_and_project_headers() {
    let _host = plugin_host();
    let creds = json!({ "access": ACCESS, "expires": FAR_FUTURE_S, "project": PROJECT });
    save_plugin_auth(
        &StateDir::resolve().unwrap(),
        SLUG,
        creds.as_object().unwrap(),
    )
    .unwrap();

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    runtime().block_on(provider.reload_auth()).unwrap();

    let headers = plugin::resolved_auth(SLUG).unwrap().headers;
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    assert_eq!(
        header("authorization"),
        Some(format!("Bearer {ACCESS}").as_str())
    );
    assert_eq!(header(PROJECT_HEADER), Some(PROJECT));
    assert!(
        header("user-agent").is_some_and(|ua| ua.starts_with("antigravity/cli/")),
        "expected antigravity user-agent header"
    );
}

#[test]
fn fetch_usage_reports_quota_buckets_and_cached_plan() {
    let (api_url, recorded) = spawn_fake_cloudcode(|path| {
        assert_eq!(path, "/v1internal:retrieveUserQuotaSummary");
        (
            200,
            json!({
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {
                                "bucketId": "gemini-weekly",
                                "displayName": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remainingFraction": 0.7863984,
                                "resetTime": WEEKLY_RESET_RFC3339,
                            },
                            {
                                "bucketId": "gemini-5h",
                                "displayName": "Five Hour Limit Remaining",
                                "window": "5h",
                                "resetTime": FIVE_HOUR_RESET_RFC3339,
                            }
                        ]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            {
                                "bucketId": "3p-weekly",
                                "displayName": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remainingFraction": 1,
                            }
                        ]
                    }
                ]
            }),
        )
    });
    let _host = plugin_host_with_api_url(Some(&api_url));
    save_cached_creds(json!({
        "access": ACCESS,
        "expires": FAR_FUTURE_S,
        "project": PROJECT,
        "plan": PLAN,
    }));

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    let usage = runtime()
        .block_on(provider.fetch_usage())
        .unwrap()
        .expect("fetch_usage should return quota");

    assert_eq!(usage.plan.as_deref(), Some(PLAN));
    assert_eq!(
        usage.limits,
        vec![
            UsageLimit {
                label: "Gemini Models (weekly)".into(),
                percentage: Some(21),
                reset_at: Some(WEEKLY_RESET_MS),
                detail: None,
            },
            UsageLimit {
                label: "Gemini Models (5h)".into(),
                percentage: Some(100),
                reset_at: Some(FIVE_HOUR_RESET_MS),
                detail: None,
            },
            UsageLimit {
                label: "Claude and GPT models (weekly)".into(),
                percentage: Some(0),
                reset_at: None,
                detail: None,
            },
        ]
    );

    let requests = recorded.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1internal:retrieveUserQuotaSummary");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some(format!("Bearer {ACCESS}").as_str())
    );
    assert!(
        requests[0]
            .user_agent
            .as_deref()
            .is_some_and(|ua| ua.starts_with("antigravity/cli/"))
    );
    assert_eq!(requests[0].body, json!({ "project": PROJECT }));
}

#[test]
fn fetch_usage_reads_plan_from_load_code_assist_when_not_cached() {
    let (api_url, recorded) = spawn_fake_cloudcode(|path| match path {
        "/v1internal:retrieveUserQuotaSummary" => (
            200,
            json!({
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {
                                "bucketId": "gemini-5h",
                                "window": "5h",
                                "remainingFraction": 0.65074635,
                                "resetTime": FIVE_HOUR_RESET_RFC3339,
                            }
                        ]
                    }
                ]
            }),
        ),
        "/v1internal:loadCodeAssist" => (
            200,
            json!({
                "currentTier": { "id": "free-tier", "name": "Antigravity" },
                "paidTier": { "id": "g1-pro-tier", "name": PLAN },
            }),
        ),
        other => panic!("unexpected path: {other}"),
    });
    let _host = plugin_host_with_api_url(Some(&api_url));
    save_cached_creds(json!({
        "access": ACCESS,
        "expires": FAR_FUTURE_S,
        "project": PROJECT,
    }));

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    let usage = runtime()
        .block_on(provider.fetch_usage())
        .unwrap()
        .expect("fetch_usage should return quota");

    assert_eq!(usage.plan.as_deref(), Some(PLAN));
    assert_eq!(usage.limits.len(), 1);
    assert_eq!(usage.limits[0].label, "Gemini Models (5h)");
    assert_eq!(usage.limits[0].percentage, Some(35));
    assert_eq!(usage.limits[0].reset_at, Some(FIVE_HOUR_RESET_MS));
    assert_eq!(recorded.lock().unwrap().len(), 2);
}

#[test]
fn fetch_usage_surfaces_upstream_http_errors() {
    let (api_url, _) =
        spawn_fake_cloudcode(|_| (403, json!({ "error": { "message": "permission denied" } })));
    let _host = plugin_host_with_api_url(Some(&api_url));
    save_cached_creds(json!({
        "access": ACCESS,
        "expires": FAR_FUTURE_S,
        "project": PROJECT,
        "plan": PLAN,
    }));

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    let err = runtime().block_on(provider.fetch_usage()).unwrap_err();
    match err {
        AgentError::Api { status, .. } => assert_eq!(status, 403),
        other => panic!("expected AgentError::Api with status 403, got {other:?}"),
    }
}

/// The quota refusal keeps its 429: maki waits it out when the user turned
/// `wait_for_quota_reset` on, and the proxy's `x-should-retry: false` stops
/// any other retry. Only the message is restated.
#[test]
fn a_spent_quota_stays_a_429_with_a_message_that_names_the_cure() {
    let (api_url, _) = spawn_fake_cloudcode(|_| {
        (
            QUOTA_STATUS,
            json!({ "error": { "code": QUOTA_STATUS, "message": QUOTA_REACHED_MESSAGE } }),
        )
    });
    let proxy_url = api_url.trim_end_matches(API_PATH).to_owned();
    let _host = plugin_host_with_urls(Some(&api_url), Some(&proxy_url));
    save_cached_creds(json!({
        "access": ACCESS,
        "expires": FAR_FUTURE_S,
        "project": PROJECT,
    }));

    let provider = plugin::create(SLUG, Timeouts::default()).unwrap();
    let model = Model::from_spec(&format!("{SLUG}/gemini-test")).unwrap();
    let (event_tx, _event_rx) = flume::unbounded();
    let err = runtime()
        .block_on(provider.stream_message(
            &model,
            &[],
            "",
            &json!([]),
            &event_tx,
            RequestOptions::default(),
            None,
        ))
        .unwrap_err();

    match err {
        AgentError::Api {
            status, message, ..
        } => {
            assert_eq!(status, QUOTA_STATUS);
            assert_eq!(message, QUOTA_USED_UP_MESSAGE);
        }
        other => panic!("expected the quota 429, got {other:?}"),
    }
}
