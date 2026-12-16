use anyhow::{bail, Context, Result};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use oauth2::{
    basic::BasicClient, AuthUrl, ClientId, CsrfToken, PkceCodeChallenge, PkceCodeVerifier,
    RedirectUrl, Scope,
};
use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;

use super::{
    ClientConfig, Clock, ConnectionState, CredentialStore, Credentials, DownloadedClient,
    GoogleHttp, GoogleSession, TokenResponse, ACTIVITY_SCOPE, MAX_CREDENTIAL_BYTES, SCOPES,
};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
#[derive(Clone)]
pub(super) struct CallbackState {
    pub(super) expected: CsrfToken,
    pub(super) host: String,
    pub(super) sender: Arc<Mutex<Option<oneshot::Sender<CallbackResult>>>>,
}

type CallbackResult = std::result::Result<String, &'static str>;

pub(super) async fn callback(
    State(state): State<CallbackState>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let result = validate_callback(&state, &headers, &params);
    let (code, message) = match result {
        Ok(result) => {
            let mut sender = state.sender.lock().unwrap_or_else(|p| p.into_inner());
            match sender.take() {
                Some(sender) => {
                    let denied = result.is_err();
                    let _ = sender.send(result);
                    if denied {
                        (
                            StatusCode::BAD_REQUEST,
                            "Authorization declined. Return to the terminal.",
                        )
                    } else {
                        (StatusCode::OK, "Authorization received. You can close this tab and return to the terminal.")
                    }
                }
                None => (
                    StatusCode::CONFLICT,
                    "This authorization callback was already used.",
                ),
            }
        }
        Err(_) => (StatusCode::BAD_REQUEST, "Invalid authorization callback."),
    };
    (
        code,
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
            ("x-content-type-options", "nosniff"),
        ],
        message,
    )
        .into_response()
}

fn validate_callback(
    state: &CallbackState,
    headers: &HeaderMap,
    params: &[(String, String)],
) -> Result<std::result::Result<String, &'static str>> {
    if headers.get("host").and_then(|v| v.to_str().ok()) != Some(state.host.as_str()) {
        bail!("invalid callback host");
    }
    let get_one = |key: &str| -> Result<Option<&str>> {
        let mut values = params
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str());
        let value = values.next();
        if values.next().is_some() {
            bail!("duplicate callback parameter");
        }
        Ok(value)
    };
    let received = get_one("state")?.context("missing callback state")?;
    if CsrfToken::new(received.into()) != state.expected {
        bail!("callback state mismatch");
    }
    if get_one("error")?.is_some() {
        if get_one("code")?.is_some() {
            bail!("ambiguous callback");
        }
        return Ok(Err("Google authorization was declined; no token saved"));
    }
    let code = get_one("code")?
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .context("missing callback code")?;
    Ok(Ok(code.to_owned()))
}

pub(super) async fn wait_callback(
    listener: tokio::net::TcpListener,
    state: CallbackState,
    receiver: oneshot::Receiver<CallbackResult>,
    timeout: Duration,
) -> Result<String> {
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let app = Router::new().route("/", get(callback)).with_state(state);
    let mut server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let received = tokio::select! {
        result = tokio::time::timeout(timeout, receiver) => match result {
            Ok(Ok(Ok(code))) => Ok(code),
            Ok(Ok(Err(error))) => Err(anyhow::anyhow!(error)),
            Ok(Err(_)) => Err(anyhow::anyhow!("authorization callback closed; no token saved")),
            Err(_) => Err(anyhow::anyhow!("authorization timed out; no token saved")),
        },
        _ = &mut server => Err(anyhow::anyhow!("authorization callback server stopped; no token saved")),
    };
    let _ = shutdown_tx.send(());
    if !server.is_finished()
        && tokio::time::timeout(Duration::from_secs(2), &mut server)
            .await
            .is_err()
    {
        server.abort();
    }
    received
}

pub(super) async fn authorize(
    store: CredentialStore,
    client_path: &Path,
    no_browser: bool,
    timeout_secs: u64,
    reconsent: bool,
    clock: Clock,
) -> Result<GoogleSession> {
    let mut bytes = Vec::new();
    File::open(client_path)
        .context("cannot read Desktop OAuth client JSON")?
        .take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
        bail!("client JSON is too large");
    }
    let downloaded: DownloadedClient = serde_json::from_slice(&bytes).map_err(|_| {
        anyhow::anyhow!("expected a Google Desktop client JSON with an installed object")
    })?;
    if downloaded.installed.client_id.is_empty() {
        bail!("client JSON has no client_id");
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let host = listener.local_addr()?.to_string();
    let redirect = format!("http://{host}/");
    let (url, expected, verifier) =
        authorization_url(&downloaded.installed.client_id, &redirect, reconsent)?;
    eprintln!("This grants read access to activity, sleep and health metrics. Tokens and a private probe report are stored locally outside the repository; the local health-mcp server reads data on demand and stores none.");
    if no_browser {
        eprintln!("Open this one-time authorization link in your system browser:\n{url}");
    } else {
        #[cfg(target_os = "macos")]
        let opener = "/usr/bin/open";
        #[cfg(not(target_os = "macos"))]
        let opener = "xdg-open";
        let opened = tokio::process::Command::new(opener)
            .arg(&url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .context("cannot open system browser; retry with --no-browser")?;
        if !opened.success() {
            bail!("cannot open system browser; retry with --no-browser");
        }
        eprintln!("Complete consent in your system browser. Waiting up to {timeout_secs} seconds.");
    }
    let (sender, receiver) = oneshot::channel();
    let state = CallbackState {
        expected,
        host,
        sender: Arc::new(Mutex::new(Some(sender))),
    };
    let code = wait_callback(listener, state, receiver, Duration::from_secs(timeout_secs)).await?;
    finish_authorization(
        store,
        Arc::new(GoogleHttp::new()?),
        downloaded.installed,
        &code,
        &redirect,
        &verifier,
        clock,
    )
    .await
}

pub(super) fn authorization_url(
    client_id: &str,
    redirect: &str,
    reconsent: bool,
) -> Result<(String, CsrfToken, PkceCodeVerifier)> {
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let client = BasicClient::new(ClientId::new(client_id.to_owned()))
        .set_auth_uri(AuthUrl::new(AUTH_URL.into())?)
        .set_redirect_uri(RedirectUrl::new(redirect.to_owned())?);
    let mut request = client
        .authorize_url(CsrfToken::new_random)
        .add_scopes(SCOPES.iter().map(|s| Scope::new((*s).into())))
        .add_extra_param("access_type", "offline")
        .set_pkce_challenge(challenge);
    if reconsent {
        request = request.add_extra_param("prompt", "consent");
    }
    let (url, expected) = request.url();
    Ok((url.to_string(), expected, verifier))
}

pub(super) async fn finish_authorization(
    store: CredentialStore,
    http: Arc<GoogleHttp>,
    client: ClientConfig,
    code: &str,
    redirect: &str,
    verifier: &PkceCodeVerifier,
    clock: Clock,
) -> Result<GoogleSession> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("client_id", client.client_id.as_str()),
        ("code", code),
        ("redirect_uri", redirect),
        ("code_verifier", verifier.secret()),
    ];
    if let Some(secret) = client.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let bytes = http.post_form(&http.token_url, &form).await?;
    let now = clock().timestamp();
    let token = GoogleHttp::decode::<TokenResponse>(&bytes)?.into_stored(None, now)?;
    let authorized_at = token.refresh_token.as_ref().map(|_| now);
    let credentials = Credentials {
        client,
        token: Some(token),
        state: ConnectionState::Unverified,
        health_user_id: None,
        verified_at: None,
        authorized_at,
    };
    store.save(&credentials)?;
    let mut session = GoogleSession {
        clock,
        store,
        http,
        credentials,
    };
    session.verify_identity().await?;
    session.require_scope(ACTIVITY_SCOPE)?;
    Ok(session)
}
