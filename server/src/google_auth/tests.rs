use super::{oauth::*, store::ensure_outside_checkout, *};
use crate::google_health::data::{BodyMeasurement, Exercise, HeartRate, Sleep};
use axum::{
    body::to_bytes,
    extract::Request,
    http::StatusCode,
    routing::{any, get},
    Json, Router,
};
use oauth2::CsrfToken;
use std::{
    collections::VecDeque,
    fs,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};
use tokio::sync::oneshot;

fn status(c: Option<&Credentials>) -> Value {
    json!(super::status(c, fixed_now().timestamp(), true))
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct Temporary(PathBuf);
impl Temporary {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "google-health-test-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        )))
    }
    fn store(&self) -> Result<CredentialStore> {
        CredentialStore::open(self.0.clone())
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct Replies {
    calls: Arc<Mutex<Vec<(String, String, String)>>>,
}
struct Mock {
    base: String,
    task: tokio::task::JoinHandle<()>,
    replies: Replies,
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Mock {
    async fn start(responses: Vec<(StatusCode, Value)>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        Self::start_with(move |_, _, _| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, json!({})))
        })
        .await
    }

    async fn start_with<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &str) -> (StatusCode, Value) + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let replies = Replies {
            calls: calls.clone(),
        };
        let app = Router::new().fallback(any(move |request: Request| {
            let handler = handler.clone();
            let calls = calls.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = to_bytes(body, 1024 * 1024).await.unwrap();
                let uri = parts.uri.to_string();
                let auth = parts
                    .headers
                    .get("authorization")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body = String::from_utf8(body.to_vec()).unwrap();
                calls
                    .lock()
                    .unwrap()
                    .push((uri.clone(), auth.clone(), body.clone()));
                let response = handler(&uri, &auth, &body);
                (response.0, Json(response.1))
            }
        }));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base,
            task,
            replies,
        }
    }
}

fn credentials(expired: bool) -> Credentials {
    Credentials {
        client: ClientConfig {
            client_id: "synthetic-client".into(),
            client_secret: Some("CLIENT_SECRET_MARKER".into()),
        },
        token: Some(StoredToken {
            access_token: "ACCESS_SECRET_MARKER".into(),
            refresh_token: Some("REFRESH_SECRET_MARKER".into()),
            expires_at: fixed_now().timestamp() + if expired { -1 } else { 3600 },
            scopes: vec![ACTIVITY_SCOPE.into()],
        }),
        state: ConnectionState::Connected,
        health_user_id: Some("PRIVATE_ID_MARKER".into()),
        verified_at: Some(123),
        authorized_at: None,
    }
}

fn test_client(temp: &Temporary, creds: &Credentials, base: &str) -> Result<GoogleClient> {
    temp.store()?.save(creds)?;
    Ok(GoogleClient::with_http(
        temp.0.clone(),
        Arc::new(GoogleHttp::mock(base)?),
    ))
}

fn refreshed() -> Value {
    json!({"access_token":"NEW_ACCESS_MARKER","token_type":"Bearer","expires_in":3600})
}
fn identity() -> Value {
    json!({"healthUserId":"PRIVATE_ID_MARKER"})
}

const STEPS_JSON: &str = r#"{"rollupDataPoints":[
    {"civilStartTime":{"date":{"year":2026,"month":10,"day":7}},"civilEndTime":{"date":{"year":2026,"month":10,"day":8}},"steps":{"countSum":"1000"}},
    {"civilStartTime":{"date":{"year":2026,"month":10,"day":8}},"civilEndTime":{"date":{"year":2026,"month":10,"day":9}},"steps":{"countSum":"0"}}
]}"#;

#[test]
fn tokens_keep_old_refresh_and_scope_but_initial_scope_is_not_inferred() -> Result<()> {
    let c = credentials(false);
    let response: TokenResponse = GoogleHttp::decode(&serde_json::to_vec(&refreshed())?)?;
    let stored = response.into_stored(c.token.as_ref(), fixed_now().timestamp())?;
    assert_eq!(
        stored.refresh_token.as_deref(),
        Some("REFRESH_SECRET_MARKER")
    );
    assert_eq!(stored.scopes, vec![ACTIVITY_SCOPE]);
    let response: TokenResponse = GoogleHttp::decode(&serde_json::to_vec(&refreshed())?)?;
    assert!(response
        .into_stored(None, fixed_now().timestamp())?
        .scopes
        .is_empty());
    let response: TokenResponse = GoogleHttp::decode(
        br#"{"access_token":"safe","token_type":"Bearer","expires_in":1,"scope":""}"#,
    )?;
    assert!(response
        .into_stored(c.token.as_ref(), fixed_now().timestamp())?
        .scopes
        .is_empty());
    Ok(())
}

#[test]
fn public_status_does_not_contain_credentials_or_identity() {
    let value = status(Some(&credentials(true)));
    let output = value.to_string();
    for private in [
        "CLIENT_SECRET_MARKER",
        "ACCESS_SECRET_MARKER",
        "REFRESH_SECRET_MARKER",
        "PRIVATE_ID_MARKER",
    ] {
        assert!(!output.contains(private));
    }
    assert_eq!(value["access_token_expired"], true);
    assert_eq!(value["activity_scope_granted"], true);
    assert_eq!(value["sleep_scope_granted"], false);
    assert_eq!(value["health_metrics_scope_granted"], false);
    assert_eq!(status(None)["sleep_scope_granted"], false);
    assert_eq!(status(None)["health_metrics_scope_granted"], false);
}

#[test]
fn credential_directory_check_allows_missing_build_checkout() -> Result<()> {
    let temporary = Temporary::new();
    let store = temporary.store()?;
    let checkout = temporary.0.join("build-checkout");
    assert!(!checkout.try_exists()?);
    ensure_outside_checkout(&temporary.0.canonicalize()?, &checkout)?;
    assert!(store.load()?.is_none());
    Ok(())
}

#[test]
fn credential_directory_check_rejects_checkout_and_symlinks_into_it() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temporary = Temporary::new();
    let _store = temporary.store()?;
    let checkout = temporary.0.join("build-checkout");
    fs::create_dir(&checkout)?;
    let checkout = checkout.canonicalize()?;
    let credentials = checkout.join("credentials");
    fs::create_dir(&credentials)?;
    ensure_outside_checkout(&temporary.0.canonicalize()?, &checkout)?;
    assert!(ensure_outside_checkout(&checkout, &checkout).is_err());
    assert!(ensure_outside_checkout(&credentials, &checkout).is_err());
    let linked_checkout = temporary.0.join("linked-checkout");
    symlink(&checkout, &linked_checkout)?;
    assert!(ensure_outside_checkout(&credentials, &linked_checkout).is_err());
    Ok(())
}

#[test]
fn failed_write_retains_the_open_error_if_cleanup_also_fails() -> Result<()> {
    let temporary = Temporary::new();
    let store = temporary.store()?;
    let blocked = temporary
        .0
        .join(format!(".credentials.json.{}.tmp", std::process::id()));
    fs::create_dir(blocked)?;
    let error = store.save(&credentials(false)).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("cannot remove temporary Google state file"));
    assert!(message.contains("cannot open protected Google state file"));
    assert!(store.load()?.is_none());
    Ok(())
}

#[test]
fn state_files_are_private_atomic_and_exclusively_owned() -> Result<()> {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    let temporary = Temporary::new();
    let store = temporary.store()?;
    store.save(&credentials(false))?;
    assert_eq!(fs::metadata(&temporary.0)?.mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(temporary.0.join("credentials.json"))?.mode() & 0o777,
        0o600
    );
    assert!(temporary.store().is_err());
    store.save(&credentials(true))?;
    assert!(store.load()?.unwrap().token.unwrap().expires_at < fixed_now().timestamp());
    assert!(!temporary
        .0
        .join(format!(".credentials.json.{}.tmp", std::process::id()))
        .exists());
    fs::set_permissions(
        temporary.0.join("credentials.json"),
        fs::Permissions::from_mode(0o644),
    )?;
    assert!(store.load().is_err());
    fs::remove_file(temporary.0.join("credentials.json"))?;
    symlink(
        temporary.0.join("credentials.lock"),
        temporary.0.join("credentials.json"),
    )?;
    assert!(store.load().is_err());
    Ok(())
}

#[test]
fn authorization_uses_read_scopes_offline_and_pkce_s256() -> Result<()> {
    let (url, state, verifier) =
        authorization_url("synthetic-client", "http://127.0.0.1:12345/", false)?;
    let url = reqwest::Url::parse(&url)?;
    let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(params["scope"], SCOPES.join(" "));
    assert_eq!(params["access_type"], "offline");
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["state"], *state.secret());
    assert!(!params.contains_key("prompt"));
    assert!((43..=128).contains(&verifier.secret().len()));
    assert!(!url.as_str().contains(verifier.secret()));
    let (url, _, _) = authorization_url("synthetic-client", "http://127.0.0.1:12345/", true)?;
    assert!(url.contains("prompt=consent"));
    Ok(())
}

fn callback_state(
    host: String,
) -> (
    CallbackState,
    oneshot::Receiver<std::result::Result<String, &'static str>>,
) {
    let (sender, receiver) = oneshot::channel();
    (
        CallbackState {
            expected: CsrfToken::new("EXPECTED_STATE".into()),
            host,
            sender: Arc::new(Mutex::new(Some(sender))),
        },
        receiver,
    )
}

#[tokio::test]
async fn callback_checks_host_state_duplicates_denial_timeout_and_single_use() -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let host = listener.local_addr()?.to_string();
    let (state, receiver) = callback_state(host.clone());
    let task = tokio::spawn(wait_callback(
        listener,
        state,
        receiver,
        Duration::from_secs(2),
    ));
    let http = reqwest::Client::new();
    let base = format!("http://{host}");
    for query in [
        "state=WRONG&code=SECRET",
        "state=EXPECTED_STATE&state=EXPECTED_STATE&code=SECRET",
        "state=EXPECTED_STATE&code=SECRET&error=denied",
    ] {
        let response = http.get(format!("{base}/?{query}")).send().await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.text().await?.contains("SECRET"));
    }
    let response = http
        .get(format!("{base}/?state=EXPECTED_STATE&code=SECRET"))
        .header("host", "attacker.invalid")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = http
        .get(format!("{base}/?state=EXPECTED_STATE&code=SECRET"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(!response.text().await?.contains("SECRET"));
    assert_eq!(task.await??, "SECRET");

    let (state, receiver) = callback_state("127.0.0.1:1".into());
    let app = Router::new().route("/", get(callback)).with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for expected in [StatusCode::BAD_REQUEST, StatusCode::CONFLICT] {
        let response = http
            .get(format!("http://{addr}/?state=EXPECTED_STATE&error=denied"))
            .header("host", "127.0.0.1:1")
            .send()
            .await?;
        assert_eq!(response.status(), expected);
    }
    assert!(receiver.await?.is_err());
    server.abort();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let (state, receiver) = callback_state(listener.local_addr()?.to_string());
    assert!(
        wait_callback(listener, state, receiver, Duration::from_millis(20))
            .await
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    Ok(())
}

#[tokio::test]
async fn auth_exchanges_code_and_checks_identity_before_connected() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![(StatusCode::OK, json!({"access_token":"ACCESS_SECRET_MARKER","refresh_token":"REFRESH_SECRET_MARKER","token_type":"Bearer","expires_in":3600,"scope":ACTIVITY_SCOPE})), (StatusCode::OK, identity())]).await;
    let (_, _, verifier) = authorization_url("synthetic-client", "http://127.0.0.1:12345/", false)?;
    let session = finish_authorization(
        temporary.store()?,
        Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials(false).client,
        "CODE_SECRET_MARKER",
        "http://127.0.0.1:12345/",
        &verifier,
        fixed_now,
    )
    .await?;
    let state = status(Some(&session.credentials));
    assert_eq!(state["connection_state"], "connected");
    assert_eq!(state["refresh_token_age_days"], 0);
    assert_eq!(state["reauth_recommended"], false);
    let calls = mock.replies.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "/token");
    let params: std::collections::HashMap<_, _> =
        reqwest::Url::parse(&format!("http://localhost/?{}", calls[0].2))?
            .query_pairs()
            .into_owned()
            .collect();
    assert_eq!(params["grant_type"], "authorization_code");
    assert_eq!(params["code_verifier"], *verifier.secret());
    assert_eq!(params["code"], "CODE_SECRET_MARKER");
    assert_eq!(calls[1].1, "Bearer ACCESS_SECRET_MARKER");
    Ok(())
}

#[tokio::test]
async fn unlinked_account_is_not_connected_and_error_is_sanitized() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![(StatusCode::BAD_REQUEST, json!({"error":{"message":"PRIVATE_SECRET_MARKER","details":[{"reason":"ACCOUNT_NOT_LINKED"}]}}))]).await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(false),
    };
    let error = session.verify_identity().await.unwrap_err().to_string();
    assert!(error.contains("ACCOUNT_NOT_LINKED"));
    assert!(!error.contains("PRIVATE_SECRET_MARKER"));
    assert_eq!(
        status(session.store.load()?.as_ref())["connection_state"],
        "account_not_linked"
    );
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn expired_token_refresh_is_serialized_and_invalid_grant_disables_reads() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![
        (StatusCode::OK, refreshed()),
        (StatusCode::OK, identity()),
        (StatusCode::OK, identity()),
        (
            StatusCode::BAD_REQUEST,
            json!({"error":"invalid_grant","error_description":"PRIVATE_SECRET_MARKER"}),
        ),
    ])
    .await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(true),
    };
    session.verify_identity().await?;
    session.verify_identity().await?;
    assert_eq!(
        mock.replies
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == "/token")
            .count(),
        1
    );
    let error = session.refresh().await.unwrap_err().to_string();
    assert!(error.contains("INVALID_GRANT"));
    assert!(!error.contains("PRIVATE_SECRET_MARKER"));
    assert!(session.verify_identity().await.is_err());
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 4);
    assert_eq!(
        status(session.store.load()?.as_ref())["connection_state"],
        "needs_authorization"
    );
    Ok(())
}

#[tokio::test]
async fn server_401_refreshes_once_and_partial_scope_blocks_only_activity() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![
        (StatusCode::UNAUTHORIZED, json!({})),
        (StatusCode::OK, refreshed()),
        (StatusCode::OK, identity()),
        (StatusCode::OK, identity()),
    ])
    .await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(false),
    };
    session.verify_identity().await?;
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
    session.credentials.token.as_mut().unwrap().scopes =
        vec!["https://www.googleapis.com/auth/googlehealth.sleep.readonly".into()];
    assert!(session
        .probe(SourceFamily::AllSources, false)
        .await
        .unwrap_err()
        .to_string()
        .contains(ACTIVITY_SCOPE));
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 4);
    assert!(!temporary.0.join("probe.json").exists());
    Ok(())
}

#[tokio::test]
async fn private_probe_is_separate_from_sanitized_output() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let temporary = Temporary::new();
    let end = fixed_now().date_naive();
    let start = end - chrono::Duration::days(7);
    let civil = |date: chrono::NaiveDate| {
        use chrono::Datelike;
        json!({"date":{"year":date.year(),"month":date.month(),"day":date.day()}})
    };
    let data = json!({"rollupDataPoints":[{"civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),"steps":{"countSum":"54321"}}]});
    let mut responses = vec![
        (StatusCode::OK, identity()),
        (StatusCode::OK, data),
        (StatusCode::OK, json!({"dataPoints":[{"sleep":{}}]})),
        (StatusCode::FORBIDDEN, json!({})),
    ];
    responses.resize_with(PROBE_TYPES.len() + 2, || (StatusCode::OK, json!({})));
    let mock = Mock::start(responses).await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(false),
    };
    let output = session.probe(SourceFamily::AllSources, false).await?;
    assert_eq!(output["data_available"], true);
    assert_eq!(output["other_types"][0]["recent_points"], 1);
    assert_eq!(
        output["other_types"][1]["error"],
        ApiError::PermissionDenied.to_string()
    );
    assert_eq!(output["other_types"][2]["recent_points"], 0);
    assert_eq!(output["families"][0]["observed_days"], 1);
    assert_eq!(output["p0_complete"], false);
    assert!(!output.to_string().contains("54321"));
    assert!(!output.to_string().contains("PRIVATE_ID_MARKER"));
    let report: Value = serde_json::from_slice(&fs::read(temporary.0.join("probe.json"))?)?;
    assert_eq!(report["families"][0]["days"][0]["steps"], 54321);
    assert_eq!(
        fs::metadata(temporary.0.join("probe.json"))?.mode() & 0o777,
        0o600
    );
    assert!(!temporary.0.join("health.db").exists());
    Ok(())
}

#[tokio::test]
async fn failed_disconnect_stops_access_and_can_retry_remote_revoke() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![
        (
            StatusCode::BAD_GATEWAY,
            json!({"message":"PRIVATE_SECRET_MARKER"}),
        ),
        (StatusCode::OK, json!({})),
    ])
    .await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(false),
    };
    assert!(session.disconnect().await.is_err());
    assert_eq!(
        status(session.store.load()?.as_ref())["remote_revocation_pending"],
        true
    );
    assert!(session.verify_identity().await.is_err());
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 1);
    session.disconnect().await?;
    assert!(session.store.load()?.unwrap().token.is_none());
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn read_retry_is_bounded_and_permission_errors_are_not_retried() -> Result<()> {
    let mock = Mock::start(vec![
        (StatusCode::TOO_MANY_REQUESTS, json!({})),
        (StatusCode::OK, identity()),
        (
            StatusCode::FORBIDDEN,
            json!({"error":{"message":"PRIVATE_SECRET_MARKER"}}),
        ),
    ])
    .await;
    let http = GoogleHttp::mock(&mock.base)?;
    assert_eq!(
        http.identity("synthetic-access").await?,
        "PRIVATE_ID_MARKER"
    );
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 2);
    assert_eq!(
        http.identity("synthetic-access").await,
        Err(ApiError::PermissionDenied)
    );
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn exhausted_transient_reads_do_not_poison_the_shared_client() -> Result<()> {
    let mock = Mock::start(vec![
        (StatusCode::BAD_GATEWAY, json!({})),
        (StatusCode::SERVICE_UNAVAILABLE, json!({})),
        (StatusCode::GATEWAY_TIMEOUT, json!({"message":"PRIVATE"})),
        (StatusCode::OK, identity()),
    ])
    .await;
    let http = GoogleHttp::mock(&mock.base)?;
    assert_eq!(http.identity("synthetic").await, Err(ApiError::Transient));
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
    assert_eq!(http.identity("synthetic").await?, "PRIVATE_ID_MARKER");
    Ok(())
}

#[tokio::test]
async fn repeated_401_requires_reauthorization_without_further_requests() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![
        (StatusCode::UNAUTHORIZED, json!({})),
        (StatusCode::OK, refreshed()),
        (StatusCode::UNAUTHORIZED, json!({})),
    ])
    .await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(false),
    };
    assert!(session.verify_identity().await.is_err());
    assert!(session.verify_identity().await.is_err());
    assert_eq!(
        status(session.store.load()?.as_ref())["connection_state"],
        "needs_authorization"
    );
    assert_eq!(
        status(session.store.load()?.as_ref())["activity_scope_granted"],
        false
    );
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn oversized_body_is_rejected_without_echoing_or_retry() -> Result<()> {
    let mock = Mock::start(vec![(
        StatusCode::OK,
        json!({"healthUserId":"x".repeat(1024*1024)}),
    )])
    .await;
    assert_eq!(
        GoogleHttp::mock(&mock.base)?
            .identity("synthetic-access")
            .await,
        Err(ApiError::InvalidResponse)
    );
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn empty_probe_stays_unknown_and_does_not_pass_p0() -> Result<()> {
    let temporary = Temporary::new();
    let mut responses = vec![(StatusCode::OK, identity()), (StatusCode::OK, json!({}))];
    responses.resize_with(PROBE_TYPES.len() + 2, || (StatusCode::OK, json!({})));
    let mock = Mock::start(responses).await;
    let mut session = GoogleSession {
        clock: fixed_now,
        store: temporary.store()?,
        http: Arc::new(GoogleHttp::mock(&mock.base)?),
        credentials: credentials(false),
    };
    let output = session.probe(SourceFamily::AllSources, false).await?;
    assert_eq!(output["data_available"], false);
    assert_eq!(output["families"][0]["unknown_days"], 7);
    assert_eq!(output["families"][0]["true_zero_days"], 0);
    assert_eq!(output["p0_complete"], false);
    Ok(())
}

#[tokio::test]
async fn daily_splits_into_90_day_windows_and_keeps_unknown_null() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![
        (StatusCode::OK, serde_json::from_str(STEPS_JSON)?),
        (StatusCode::OK, json!({})),
    ])
    .await;
    let client = test_client(&temporary, &credentials(false), &mock.base)?;
    // Two windows: [07-16, 10-14) carries STEPS_JSON, [10-14, 10-15) is empty.
    let start = NaiveDate::from_ymd_opt(2026, 7, 16).unwrap();
    let last = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
    let output = json!(client.daily_steps(start, last).await?);
    let days = output["days"].as_array().unwrap();
    assert_eq!(days.len(), 91);
    assert_eq!(days[83]["steps"], 1000);
    assert_eq!(days[84]["presence"], "true_zero");
    assert_eq!(days[90]["steps"], Value::Null);
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 2);
    assert!(!output.to_string().contains("PRIVATE_ID_MARKER"));
    assert!(client.daily_steps(last, start).await.is_err());
    Ok(())
}

#[tokio::test]
async fn daily_activity_keeps_units_missing_days_and_calories_separate() -> Result<()> {
    let start = NaiveDate::from_ymd_opt(2026, 10, 9).unwrap();
    let civil = |date: NaiveDate| {
        use chrono::Datelike;
        json!({"date":{"year":date.year(),"month":date.month(),"day":date.day()}})
    };
    let response = |field: &str, value: Value| {
        json!({"rollupDataPoints":[{
            "civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),field:value
        }]})
    };
    let dist = response("distance", json!({"millimetersSum":"1500500"}));
    let active = response("activeEnergyBurned", json!({"kcalSum":75.5}));
    let total = response("totalCalories", json!({"kcalSum":1500.0}));
    let temporary = Temporary::new();
    let mock = Mock::start_with(move |uri, _, _| {
        if uri.contains("/distance/") {
            (StatusCode::OK, dist.clone())
        } else if uri.contains("/active-energy-burned/") {
            (StatusCode::OK, active.clone())
        } else if uri.contains("/total-calories/") {
            (StatusCode::OK, total.clone())
        } else {
            (StatusCode::NOT_FOUND, json!({}))
        }
    })
    .await;
    let client = test_client(&temporary, &credentials(false), &mock.base)?;
    let result = json!(
        client
            .daily_activity(start, start.succ_opt().unwrap())
            .await?
    );
    assert_eq!(result["days"][0]["distance_meters"], 1500.5);
    assert_eq!(result["days"][0]["active_calories_kcal"], 75.5);
    assert_eq!(result["days"][0]["total_calories_kcal"], 1500.0);
    assert!(result["days"][1]["distance_meters"].is_null());
    assert!(result["days"][1]["total_calories_kcal"].is_null());
    assert!(!result.to_string().contains("PRIVATE_ID"));
    {
        let calls = mock.replies.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls
            .iter()
            .any(|c| c.0.contains("/distance/dataPoints:dailyRollUp")));
        assert!(calls
            .iter()
            .any(|c| c.0.contains("/active-energy-burned/dataPoints:dailyRollUp")));
        assert!(calls
            .iter()
            .any(|c| c.0.contains("/total-calories/dataPoints:dailyRollUp")));
        for call in calls.iter() {
            let body: Value = serde_json::from_str(&call.2)?;
            assert_eq!(body["windowSizeDays"], 1);
            assert_eq!(
                body["dataSourceFamily"],
                "users/me/dataSourceFamilies/all-sources"
            );
        }
    }
    // 20-day range: 1 call each for distance/active-energy-burned (90d cap), 2 for total-calories (14d cap).
    let window_mock = Mock::start(vec![(StatusCode::OK, json!({})); 4]).await;
    let client = GoogleClient::with_http(
        temporary.0.clone(),
        Arc::new(GoogleHttp::mock(&window_mock.base)?),
    );
    let twenty = json!(
        client
            .daily_activity(start, start + chrono::Duration::days(19))
            .await?
    );
    assert_eq!(twenty["days"].as_array().unwrap().len(), 20);
    assert_eq!(window_mock.replies.calls.lock().unwrap().len(), 4);

    // 92-day range: 2 distance + 2 active-energy-burned + 7 total-calories = 11 concurrent windows.
    let full_mock = Mock::start(vec![(StatusCode::OK, json!({})); 11]).await;
    let client = GoogleClient::with_http(
        temporary.0.clone(),
        Arc::new(GoogleHttp::mock(&full_mock.base)?),
    );
    let full_end = fixed_now().date_naive();
    let full_start = full_end - chrono::Duration::days(91);
    let full = json!(client.daily_activity(full_start, full_end).await?);
    assert_eq!(full["days"].as_array().unwrap().len(), 92);
    assert_eq!(full["days"][90]["complete"], true);
    assert_eq!(full["days"][91]["complete"], false);
    assert!(client
        .daily_activity(full_end, full_end.succ_opt().unwrap())
        .await
        .is_err());
    assert_eq!(full_mock.replies.calls.lock().unwrap().len(), 11);
    Ok(())
}

#[tokio::test]
async fn record_reads_refresh_paginate_encode_filters_and_check_each_scope() -> Result<()> {
    let temporary = Temporary::new();
    let mock = Mock::start(vec![
        (StatusCode::UNAUTHORIZED,json!({"error":{"message":"PRIVATE_SECRET"}})),
        (StatusCode::OK,refreshed()),
        (StatusCode::OK,json!({"dataPoints":[{"name":"PRIVATE_ID","sleep":{
            "interval":{"startTime":"2026-10-10T17:00:00Z","endTime":"2026-10-11T01:00:00Z"},
            "summary":{"minutesAsleep":"420"}}}],"nextPageToken":"next+/=&"})),
        (StatusCode::OK,json!({})),
        (StatusCode::OK,json!({"dataPoints":[{"heartRate":{"sampleTime":{"physicalTime":"2026-10-10T17:00:00Z"},"beatsPerMinute":"70"}}]})),
    ]).await;
    let mut creds = credentials(false);
    creds.token.as_mut().unwrap().scopes = vec![
        google_health::SLEEP_SCOPE.into(),
        google_health::METRICS_SCOPE.into(),
    ];
    let client = test_client(&temporary, &creds, &mock.base)?;
    let filter = "sleep.interval.civil_end_time >= \"2026-10-11\" AND sleep.interval.civil_end_time < \"2026-10-12\"";
    let first = json!(
        client
            .records::<Sleep>(RecordKind::Sleep, filter, None, false)
            .await?
    );
    assert_eq!(first["records"][0]["summary"]["minutes_asleep"], 420);
    assert!(!first.to_string().contains("PRIVATE_ID"));
    let second = json!(
        client
            .records::<Sleep>(
                RecordKind::Sleep,
                filter,
                first["next_page_token"].as_str(),
                false,
            )
            .await?
    );
    assert_eq!(second["has_more"], false);
    let rate = json!(
        client
            .records::<HeartRate>(
                RecordKind::HeartRate,
                "heart_rate.sample_time.physical_time >= \"2026-10-10T00:00:00Z\"",
                None,
                false,
            )
            .await?
    );
    assert_eq!(rate["records"][0]["beats_per_minute"], 70);
    assert!(client
        .records::<Exercise>(RecordKind::Exercise, "unused", None, false)
        .await
        .is_err());
    let calls = mock.replies.calls.lock().unwrap();
    assert_eq!(calls.len(), 5);
    let url = reqwest::Url::parse(&format!("{}{}", mock.base, calls[3].0))?;
    let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(query.get("filter").map(|s| s.as_ref()), Some(filter));
    assert_eq!(query.get("pageToken").map(|s| s.as_ref()), Some("next+/=&"));
    assert!(!query.contains_key("dataSourceFamily"));
    assert_eq!(calls[2].1, "Bearer NEW_ACCESS_MARKER");
    Ok(())
}

#[tokio::test]
async fn record_reads_stop_after_repeated_401_or_scope_loss() -> Result<()> {
    for lose_scope in [false, true] {
        let temporary = Temporary::new();
        let mut refreshed = refreshed();
        if lose_scope {
            refreshed["scope"] = json!(ACTIVITY_SCOPE);
        }
        let mock = Mock::start(vec![
            (StatusCode::UNAUTHORIZED, json!({})),
            (StatusCode::OK, refreshed),
            (StatusCode::UNAUTHORIZED, json!({})),
        ])
        .await;
        let mut creds = credentials(false);
        creds
            .token
            .as_mut()
            .unwrap()
            .scopes
            .push(google_health::SLEEP_SCOPE.into());
        let client = test_client(&temporary, &creds, &mock.base)?;
        assert!(client
            .records::<Sleep>(RecordKind::Sleep, "unused", None, false)
            .await
            .is_err());
        assert!(client
            .records::<Sleep>(RecordKind::Sleep, "unused", None, false)
            .await
            .is_err());
        assert_eq!(
            mock.replies.calls.lock().unwrap().len(),
            if lose_scope { 2 } else { 3 }
        );
        if !lose_scope {
            assert_eq!(
                json!(client.cached_status().await?)["connection_state"],
                "needs_authorization"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_reads_and_status_do_not_block_on_http_io() -> Result<()> {
    let temporary = Temporary::new();
    let mut creds = credentials(false);
    creds
        .token
        .as_mut()
        .unwrap()
        .scopes
        .push(SLEEP_SCOPE.into());
    let steps_started = Arc::new(tokio::sync::Notify::new());
    let release_steps = Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = Router::new().fallback(any({
        let steps_started = steps_started.clone();
        let release_steps = release_steps.clone();
        move |request: Request| {
            let steps_started = steps_started.clone();
            let release_steps = release_steps.clone();
            async move {
                if request.uri().path().contains("/steps/") {
                    steps_started.notify_one();
                    release_steps.notified().await;
                }
                (StatusCode::OK, Json(json!({})))
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = test_client(&temporary, &creds, &base)?;
    let day = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
    let slow = tokio::spawn({
        let client = client.clone();
        async move { client.daily_steps(day, day).await }
    });
    steps_started.notified().await;
    assert_eq!(
        json!(client.cached_status().await?)["connection_state"],
        "connected"
    );
    let sleep = json!(
        client
            .records::<Sleep>(
                RecordKind::Sleep,
                "sleep.interval.civil_end_time >= \"2026-10-10\"",
                None,
                false,
            )
            .await?
    );
    assert_eq!(sleep["records"], json!([]));
    release_steps.notify_one();
    assert_eq!(json!(slow.await??)["days"][0]["date"], "2026-10-10");
    server.abort();
    Ok(())
}

#[tokio::test]
async fn single_flight_401_refresh_hits_token_endpoint_once() -> Result<()> {
    let temporary = Temporary::new();
    let mut creds = credentials(false);
    creds
        .token
        .as_mut()
        .unwrap()
        .scopes
        .push(SLEEP_SCOPE.into());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let token_calls = Arc::new(AtomicU64::new(0));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = Router::new().fallback(any({
        let barrier = barrier.clone();
        let token_calls = token_calls.clone();
        move |request: Request| {
            let barrier = barrier.clone();
            let token_calls = token_calls.clone();
            async move {
                if request.uri().path() == "/token" {
                    token_calls.fetch_add(1, Ordering::SeqCst);
                    return (StatusCode::OK, Json(refreshed()));
                }
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer ACCESS_SECRET_MARKER" {
                    barrier.wait().await;
                    return (StatusCode::UNAUTHORIZED, Json(json!({})));
                }
                (StatusCode::OK, Json(json!({})))
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = test_client(&temporary, &creds, &base)?;
    let day = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
    let (a, b) = tokio::join!(
        client.daily_steps(day, day),
        client.records::<Sleep>(RecordKind::Sleep, "unused", None, false)
    );
    assert!(a.is_ok());
    assert!(b.is_ok());
    assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    server.abort();
    Ok(())
}

#[test]
fn authorized_at_is_backward_compatible_and_warns_after_six_days() -> Result<()> {
    let legacy: Credentials = serde_json::from_value(json!({
        "client": {"client_id": "synthetic"},
        "token": {
            "access_token": "A",
            "refresh_token": "R",
            "expires_at": fixed_now().timestamp() + 3600,
            "scopes": [ACTIVITY_SCOPE]
        },
        "state": "connected",
        "health_user_id": null,
        "verified_at": null
    }))?;
    let legacy_status = status(Some(&legacy));
    assert!(legacy_status["refresh_token_age_days"].is_null());
    assert_eq!(legacy_status["reauth_recommended"], false);

    let mut five_days = credentials(false);
    five_days.authorized_at = Some(fixed_now().timestamp() - 5 * 86_400 - 60);
    let s5 = status(Some(&five_days));
    assert_eq!(s5["refresh_token_age_days"], 5);
    assert_eq!(s5["reauth_recommended"], false);

    let mut six_days = credentials(false);
    six_days.authorized_at = Some(fixed_now().timestamp() - 6 * 86_400);
    let s6 = status(Some(&six_days));
    assert_eq!(s6["refresh_token_age_days"], 6);
    assert_eq!(s6["reauth_recommended"], true);
    Ok(())
}

#[tokio::test]
async fn daily_heart_rate_92_days_body_and_reconcile_endpoints() -> Result<()> {
    let temporary = Temporary::new();
    let mut creds = credentials(false);
    creds
        .token
        .as_mut()
        .unwrap()
        .scopes
        .push(METRICS_SCOPE.into());
    let mock = Mock::start_with(|uri, _, _| {
        if uri.contains("dataPoints:reconcile") {
            (
                StatusCode::OK,
                json!({"dataPoints":[{"dataPointName":"users/1/dataTypes/weight/dataPoints/r1",
                    "weight":{"sampleTime":{"physicalTime":"2026-10-10T08:00:00Z"},"weightGrams":70250}}],
                    "nextPageToken":"reconcile-2"}),
            )
        } else {
            (StatusCode::OK, json!({}))
        }
    })
    .await;
    let client = test_client(&temporary, &creds, &mock.base)?;
    let end = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
    let start = end - chrono::Duration::days(91);
    let hr = json!(client.daily_heart_rate(start, end).await?);
    assert_eq!(hr["days"].as_array().unwrap().len(), 92);
    assert!(hr["days"][0]["avg_bpm"].is_null());
    // 92 days / 14-day window = 7 requests.
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 7);

    let weight = json!(
        client
            .records::<BodyMeasurement>(
                RecordKind::Weight,
                "weight.sample_time.civil_time >= \"2026-10-10\"",
                None,
                true,
            )
            .await?
    );
    assert_eq!(weight["records"][0]["weight_kg"], 70.25);
    assert_eq!(weight["next_page_token"], "reconcile-2");
    assert!(!weight.to_string().contains("dataPointName"));
    let calls = mock.replies.calls.lock().unwrap();
    let last_uri = &calls.last().unwrap().0;
    assert!(last_uri.contains("/dataTypes/weight/dataPoints:reconcile"));
    assert!(last_uri.contains("dataSourceFamily=users%2Fme%2FdataSourceFamilies%2Fall-sources"));
    Ok(())
}

#[tokio::test]
async fn health_summary_partial_grants_only_query_allowed_requested_metrics() -> Result<()> {
    let temporary = Temporary::new();
    // Only ACTIVITY_SCOPE granted; METRICS_SCOPE and SLEEP_SCOPE missing.
    let creds = credentials(false);
    let mock = Mock::start_with(|uri, _, _| {
        if uri.contains("/steps/") {
            (
                StatusCode::OK,
                json!({"rollupDataPoints":[
                    {"civilStartTime":{"date":{"year":2026,"month":12,"day":16}},
                     "civilEndTime":{"date":{"year":2026,"month":12,"day":17}},
                     "steps":{"countSum":"4200"}},
                    {"civilStartTime":{"date":{"year":2026,"month":12,"day":17}},
                     "civilEndTime":{"date":{"year":2026,"month":12,"day":18}},
                     "steps":{"countSum":"0"}}
                ]}),
            )
        } else {
            (StatusCode::OK, json!({"rollupDataPoints":[]}))
        }
    })
    .await;
    let client = test_client(&temporary, &creds, &mock.base)?;
    let start = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
    let (summary, requests) = client
        .health_summary(start, today, &crate::summary::SummaryMetric::ALL)
        .await?;
    let value = json!(summary);
    // 1 steps + 3 activity windows = 4 upstream requests; zero for heart_rate/sleep.
    assert_eq!(requests, 4);
    {
        let calls = mock.replies.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert!(!calls
            .iter()
            .any(|(u, _, _)| u.contains("/heart-rate/") || u.contains("/sleep/")));
    }

    assert_eq!(value["metrics"]["steps"]["status"], "ok");
    assert_eq!(value["metrics"]["steps"]["observed_days"], 2);
    assert_eq!(value["metrics"]["activity"]["status"], "ok");
    assert_eq!(value["metrics"]["activity"]["observed_days"], 0);
    assert_eq!(value["metrics"]["activity"]["missing_days"], 2);
    assert_eq!(
        value["metrics"]["heart_rate"]["status"],
        "permission_denied"
    );
    assert!(value["metrics"]["heart_rate"]["observed_days"].is_null());
    assert!(value["metrics"]["heart_rate"]["missing_days"].is_null());
    assert_eq!(value["metrics"]["sleep"]["status"], "permission_denied");
    assert!(value["metrics"]["sleep"]["observed_days"].is_null());
    assert_eq!(value["days"][0]["complete"], true);
    assert_eq!(value["days"][0]["steps"], 4200);
    assert_eq!(value["days"][1]["complete"], false);
    assert_eq!(value["days"][1]["steps"], 0);

    // Requesting only steps queries only steps (1 request).
    let before = mock.replies.calls.lock().unwrap().len();
    let (steps_only, step_reqs) = client
        .health_summary(start, today, &[crate::summary::SummaryMetric::Steps])
        .await?;
    assert_eq!(step_reqs, 1);
    assert_eq!(mock.replies.calls.lock().unwrap().len() - before, 1);
    let steps_json = json!(steps_only);
    assert!(steps_json["metrics"].get("activity").is_none());
    Ok(())
}

#[tokio::test]
async fn health_summary_never_reports_failed_or_truncated_pages_as_complete() -> Result<()> {
    let temporary = Temporary::new();
    let mut creds = credentials(false);
    creds.token.as_mut().unwrap().scopes = SCOPES.iter().map(|s| (*s).to_owned()).collect();

    // Case 1: sleep page 1 succeeds, page 2 fails (400); total-calories fails; steps returns truncated rollup nextPageToken.
    let mock = Mock::start_with(|uri, _, _| {
        if uri.contains("/steps/") {
            (
                StatusCode::OK,
                json!({"rollupDataPoints":[],"nextPageToken":"truncated-rollup"}),
            )
        } else if uri.contains("/total-calories/") {
            (StatusCode::BAD_REQUEST, json!({"error":{"message":"SECRET"}}))
        } else if uri.contains("/sleep/dataPoints:reconcile") {
            if uri.contains("pageToken=p2") {
                (StatusCode::BAD_REQUEST, json!({"error":{"message":"SECRET"}}))
            } else {
                (
                    StatusCode::OK,
                    json!({"dataPoints":[
                        {"sleep":{"interval":{"startTime":"2026-10-09T15:00:00Z","endTime":"2026-10-09T23:00:00Z","endUtcOffset":"28800s"},
                         "summary":{"minutesAsleep":"420"}}}
                    ],"nextPageToken":"p2"}),
                )
            }
        } else {
            (StatusCode::OK, json!({"rollupDataPoints":[]}))
        }
    })
    .await;
    let client = test_client(&temporary, &creds, &mock.base)?;
    let day = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
    let (summary, _) = client
        .health_summary(day, day, &crate::summary::SummaryMetric::ALL)
        .await?;
    let v = json!(summary);
    assert_eq!(v["metrics"]["steps"]["status"], "error");
    assert_eq!(v["metrics"]["activity"]["status"], "error");
    assert_eq!(v["metrics"]["heart_rate"]["status"], "ok");
    assert_eq!(v["metrics"]["sleep"]["status"], "error");
    assert!(v["days"][0]["steps"].is_null());
    assert!(v["days"][0]["activity"].is_null());
    assert!(v["days"][0]["sleep"].is_null());
    assert!(!v.to_string().contains("SECRET"));

    // Case 2: sleep repeats page token or exceeds page cap -> error, never complete.
    let page_seq = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seq_clone = page_seq.clone();
    let cap_mock = Mock::start_with(move |uri, _, _| {
        if uri.contains("/sleep/dataPoints:reconcile") {
            let n = seq_clone.fetch_add(1, Ordering::Relaxed) + 1;
            (
                StatusCode::OK,
                json!({"dataPoints":[],"nextPageToken":format!("tok-{n}")}),
            )
        } else {
            (StatusCode::OK, json!({"rollupDataPoints":[]}))
        }
    })
    .await;
    let cap_client = test_client(&temporary, &creds, &cap_mock.base)?;
    let (capped, _) = cap_client
        .health_summary(day, day, &[crate::summary::SummaryMetric::Sleep])
        .await?;
    assert_eq!(json!(capped)["metrics"]["sleep"]["status"], "error");
    assert_eq!(page_seq.load(Ordering::Relaxed), 20);
    Ok(())
}

#[tokio::test]
async fn summary_timeout_preserves_successful_metrics() {
    use crate::summary::{MetricOutcome, SummaryMetric};
    let metrics = [SummaryMetric::Steps, SummaryMetric::Sleep];
    let scopes = metrics.map(|metric| metric.scope().to_owned());
    let (steps, sleep) = tokio::join!(
        client::run_summary_metric(
            &metrics,
            SummaryMetric::Steps,
            &scopes,
            Duration::ZERO,
            || async { Ok(42) }
        ),
        client::run_summary_metric(
            &metrics,
            SummaryMetric::Sleep,
            &scopes,
            Duration::ZERO,
            std::future::pending::<Result<()>>
        ),
    );
    assert!(matches!(steps, Some(MetricOutcome::Ok(42))));
    assert!(matches!(sleep, Some(MetricOutcome::Error(message)) if message.contains("timed out")));
}

#[tokio::test]
async fn health_summary_bounds_concurrency_and_matches_individual_tools_on_seven_day_window(
) -> Result<()> {
    use std::sync::atomic::AtomicUsize;

    let temporary = Temporary::new();
    let mut creds = credentials(false);
    creds.token.as_mut().unwrap().scopes = SCOPES.iter().map(|s| (*s).to_owned()).collect();

    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let arrivals = Arc::new(AtomicUsize::new(0));
    let first_batch = Arc::new(tokio::sync::Barrier::new(4));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = Router::new().fallback(any({
        let in_flight = in_flight.clone();
        let peak = peak.clone();
        let arrivals = arrivals.clone();
        move |request: Request| {
            let in_flight = in_flight.clone();
            let peak = peak.clone();
            let arrivals = arrivals.clone();
            let first_batch = first_batch.clone();
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                // Hold only the first four requests of each summary. Later pages
                // and the individual tool calls must be able to run serially.
                if arrivals.fetch_add(1, Ordering::SeqCst) < 4 {
                    first_batch.wait().await;
                }
                tokio::task::yield_now().await;
                let (parts, body) = request.into_parts();
                let body_bytes = to_bytes(body, 1024 * 1024).await.unwrap();
                let uri = parts.uri.to_string();
                let req_json: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                let window_contains = |y: i32, m: u32, d: u32| -> bool {
                    let parse_civil = |k: &str| {
                        let date = &req_json["range"][k]["date"];
                        NaiveDate::from_ymd_opt(
                            date["year"].as_i64().unwrap_or(0) as i32,
                            date["month"].as_u64().unwrap_or(0) as u32,
                            date["day"].as_u64().unwrap_or(0) as u32,
                        )
                    };
                    let target = NaiveDate::from_ymd_opt(y, m, d).unwrap();
                    parse_civil("start").zip(parse_civil("end")).is_some_and(
                        |(ws, we)| target >= ws && target < we,
                    )
                };
                let resp = if uri.contains("/steps/") {
                    let mut pts = Vec::new();
                    for (day, count) in [(11, "7500"), (13, "0"), (17, "1200")] {
                        if window_contains(2026, 12, day) {
                            pts.push(json!({"civilStartTime":{"date":{"year":2026,"month":12,"day":day}},
                                "civilEndTime":{"date":{"year":2026,"month":12,"day":day + 1}},
                                "steps":{"countSum":count}}));
                        }
                    }
                    json!({"rollupDataPoints": pts})
                } else if uri.contains("/distance/") {
                    let pts = if window_contains(2026, 12, 11) {
                        vec![json!({"civilStartTime":{"date":{"year":2026,"month":12,"day":11}},
                            "civilEndTime":{"date":{"year":2026,"month":12,"day":12}},
                            "distance":{"millimetersSum":"5500000"}})]
                    } else {
                        vec![]
                    };
                    json!({"rollupDataPoints": pts})
                } else if uri.contains("/active-energy-burned/") {
                    let pts = if window_contains(2026, 12, 11) {
                        vec![json!({"civilStartTime":{"date":{"year":2026,"month":12,"day":11}},
                            "civilEndTime":{"date":{"year":2026,"month":12,"day":12}},
                            "activeEnergyBurned":{"kcalSum":320.5}})]
                    } else {
                        vec![]
                    };
                    json!({"rollupDataPoints": pts})
                } else if uri.contains("/total-calories/") {
                    let pts = if window_contains(2026, 12, 11) {
                        vec![json!({"civilStartTime":{"date":{"year":2026,"month":12,"day":11}},
                            "civilEndTime":{"date":{"year":2026,"month":12,"day":12}},
                            "totalCalories":{"kcalSum":1980.0}})]
                    } else {
                        vec![]
                    };
                    json!({"rollupDataPoints": pts})
                } else if uri.contains("/heart-rate/dataPoints:dailyRollUp") {
                    let mut pts = Vec::new();
                    if window_contains(2026, 12, 11) {
                        pts.push(json!({"civilStartTime":{"date":{"year":2026,"month":12,"day":11}},
                            "civilEndTime":{"date":{"year":2026,"month":12,"day":12}},
                            "heartRate":{"beatsPerMinuteAvg":66.5,"beatsPerMinuteMin":51.0,"beatsPerMinuteMax":122.0}}));
                    }
                    if window_contains(2026, 12, 17) {
                        pts.push(json!({"civilStartTime":{"date":{"year":2026,"month":12,"day":17}},
                            "civilEndTime":{"date":{"year":2026,"month":12,"day":18}},
                            "heartRate":{"beatsPerMinuteAvg":70.0,"beatsPerMinuteMin":55.0,"beatsPerMinuteMax":105.0}}));
                    }
                    json!({"rollupDataPoints": pts})
                } else if uri.contains("/sleep/dataPoints:reconcile") {
                    if uri.contains("pageToken=sleep-p2") {
                        json!({"dataPoints":[
                            {"sleep":{"interval":{"startTime":"2026-12-16T15:30:00Z","endTime":"2026-12-16T23:00:00Z","endUtcOffset":"28800s"},
                             "summary":{"minutesAsleep":"420","minutesInSleepPeriod":"450","minutesAwake":"30"},
                             "metadata":{"mainSleep":true}}}
                        ]})
                    } else {
                        json!({"dataPoints":[
                            {"sleep":{"interval":{"startTime":"2026-12-10T15:00:00Z","endTime":"2026-12-10T23:00:00Z","endUtcOffset":"28800s"},
                             "summary":{"minutesAsleep":"450","minutesInSleepPeriod":"480","minutesAwake":"30"},
                             "metadata":{"mainSleep":true}}}
                        ],"nextPageToken":"sleep-p2"})
                    }
                } else {
                    json!({})
                };
                in_flight.fetch_sub(1, Ordering::SeqCst);
                (StatusCode::OK, Json(resp))
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = test_client(&temporary, &creds, &base)?;

    // 7-day overview ending on today (2026-12-17).
    let start = NaiveDate::from_ymd_opt(2026, 12, 11).unwrap();
    let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
    let (summary, summary_reqs) = client
        .health_summary(start, today, &crate::summary::SummaryMetric::ALL)
        .await?;
    let payload_bytes = serde_json::to_vec(&summary)?.len();
    assert_eq!(peak.load(Ordering::SeqCst), 4);
    // 1 steps + 3 activity + 1 HR + 2 sleep pages = 7 upstream requests.
    assert_eq!(summary_reqs, 7);
    assert!(
        payload_bytes < 8 * 1024,
        "unexpectedly large 7d payload: {payload_bytes}B"
    );

    // Compare against individual tool calls on identical synthetic data.
    let ind_steps = json!(client.daily_steps(start, today).await?);
    let ind_activity = json!(client.daily_activity(start, today).await?);
    let ind_hr = json!(client.daily_heart_rate(start, today).await?);
    let sum_json = json!(summary);
    assert_eq!(sum_json["days"].as_array().unwrap().len(), 7);
    for i in 0..7 {
        assert_eq!(sum_json["days"][i]["date"], ind_steps["days"][i]["date"]);
        assert_eq!(
            sum_json["days"][i]["complete"],
            ind_steps["days"][i]["complete"]
        );
        assert_eq!(sum_json["days"][i]["steps"], ind_steps["days"][i]["steps"]);
        if ind_activity["days"][i]["distance_meters"].is_null()
            && ind_activity["days"][i]["active_calories_kcal"].is_null()
            && ind_activity["days"][i]["total_calories_kcal"].is_null()
        {
            assert!(sum_json["days"][i]["activity"].is_null());
        } else {
            assert_eq!(
                sum_json["days"][i]["activity"]["distance_meters"],
                ind_activity["days"][i]["distance_meters"]
            );
            assert_eq!(
                sum_json["days"][i]["activity"]["active_calories_kcal"],
                ind_activity["days"][i]["active_calories_kcal"]
            );
            assert_eq!(
                sum_json["days"][i]["activity"]["total_calories_kcal"],
                ind_activity["days"][i]["total_calories_kcal"]
            );
        }
        if ind_hr["days"][i]["avg_bpm"].is_null() {
            assert!(sum_json["days"][i]["heart_rate"].is_null());
        } else {
            assert_eq!(
                sum_json["days"][i]["heart_rate"]["avg_bpm"],
                ind_hr["days"][i]["avg_bpm"]
            );
            assert_eq!(
                sum_json["days"][i]["heart_rate"]["min_bpm"],
                ind_hr["days"][i]["min_bpm"]
            );
            assert_eq!(
                sum_json["days"][i]["heart_rate"]["max_bpm"],
                ind_hr["days"][i]["max_bpm"]
            );
        }
    }
    let filter = RecordKind::Sleep.filter(start, today.succ_opt().unwrap());
    let first = client
        .records::<Sleep>(RecordKind::Sleep, &filter, None, true)
        .await?;
    let token = first.next_page_token.as_deref().unwrap();
    let second = client
        .records::<Sleep>(RecordKind::Sleep, &filter, Some(token), true)
        .await?;
    assert!(!second.has_more);
    for (index, page) in [(0, first), (6, second)] {
        assert_eq!(page.records.len(), 1);
        let sleep = &sum_json["days"][index]["sleep"];
        assert_eq!(sleep["sessions"], 1);
        let record = json!(page.records[0]);
        for field in ["minutes_asleep", "minutes_in_sleep_period", "minutes_awake"] {
            assert_eq!(sleep[field], record["summary"][field]);
        }
    }
    assert_eq!(sum_json["days"][6]["complete"], false);
    assert_eq!(sum_json["metrics"]["sleep"]["observed_days"], 2);
    assert_eq!(sum_json["metrics"]["sleep"]["missing_days"], 5);

    // 31-day window also respects global concurrency cap of 4 across 11 requests.
    peak.store(0, Ordering::SeqCst);
    arrivals.store(0, Ordering::SeqCst);
    let start_31 = NaiveDate::from_ymd_opt(2026, 11, 17).unwrap();
    let (summary_31, reqs_31) = client
        .health_summary(start_31, today, &crate::summary::SummaryMetric::ALL)
        .await?;
    assert_eq!(summary_31.requested_days, 31);
    // 1 steps + (1 dist + 1 active + 3 total) + 3 HR + 2 sleep pages = 11 requests.
    assert_eq!(reqs_31, 11);
    assert_eq!(peak.load(Ordering::SeqCst), 4);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn health_trends_fetches_once_handles_partial_grants_and_isolates_errors() -> Result<()> {
    let temporary = Temporary::new();
    // Case 1: full grants, window_days=30 fetches each metric once over 60 combined days.
    let mut full_creds = credentials(false);
    full_creds.token.as_mut().unwrap().scopes = SCOPES.iter().map(|s| (*s).to_owned()).collect();
    let mock = Mock::start_with(|uri, _, _| {
        if uri.contains("/sleep/dataPoints:reconcile") {
            (StatusCode::OK, json!({"dataPoints":[]}))
        } else {
            (StatusCode::OK, json!({"rollupDataPoints":[]}))
        }
    })
    .await;
    let client = test_client(&temporary, &full_creds, &mock.base)?;
    let (trends, requests) = client
        .health_trends(30, None, &crate::summary::SummaryMetric::ALL)
        .await?;
    // 1 steps + (1 distance + 1 active + 5 total) activity + 5 HR + 1 sleep = 14 requests.
    assert_eq!(requests, 14);
    assert_eq!(mock.replies.calls.lock().unwrap().len(), 14);
    assert_eq!(
        trends.previous_period.start_date,
        NaiveDate::from_ymd_opt(2026, 10, 18).unwrap()
    );
    assert_eq!(
        trends.current_period.end_date,
        NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
    );

    // Case 2: partial grants skip missing scopes and a failed metric leaves others intact.
    let partial_creds = credentials(false);
    let fail_mock = Mock::start_with(|uri, _, _| {
        if uri.contains("/steps/") {
            (
                StatusCode::OK,
                json!({"rollupDataPoints":[
                    {"civilStartTime":{"date":{"year":2026,"month":12,"day":16}},
                     "civilEndTime":{"date":{"year":2026,"month":12,"day":17}},
                     "steps":{"countSum":"3000"}}
                ]}),
            )
        } else if uri.contains("/total-calories/") {
            (
                StatusCode::BAD_REQUEST,
                json!({"error":{"message":"SECRET"}}),
            )
        } else {
            (StatusCode::OK, json!({"rollupDataPoints":[]}))
        }
    })
    .await;
    let partial_client = test_client(&temporary, &partial_creds, &fail_mock.base)?;
    let (partial, partial_reqs) = partial_client
        .health_trends(7, None, &crate::summary::SummaryMetric::ALL)
        .await?;
    // Only steps (1) + activity (3) are queried; HR and sleep scopes are absent.
    assert_eq!(partial_reqs, 4);
    let v = json!(partial);
    assert_eq!(v["metrics"]["steps"]["status"], "ok");
    assert_eq!(
        v["metrics"]["steps"]["series"]["steps"]["days"][6]["value"],
        3000.0
    );
    assert_eq!(v["metrics"]["activity"]["status"], "error");
    assert!(v["metrics"]["activity"]["series"].is_null());
    assert!(!v.to_string().contains("SECRET"));
    assert_eq!(v["metrics"]["heart_rate"]["status"], "permission_denied");
    assert!(v["metrics"]["heart_rate"]["series"].is_null());
    assert_eq!(v["metrics"]["sleep"]["status"], "permission_denied");
    assert!(v["metrics"]["sleep"]["series"].is_null());
    Ok(())
}
