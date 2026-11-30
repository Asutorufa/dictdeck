//! OAuth 2.1 authorization server for the `/mcp` endpoint.
//!
//! The owner signs in with `AUTH_USERNAME` / `AUTH_PASSWORD` on the consent page.
//! Every approval creates one grant; codes, access tokens and refresh tokens all
//! point at it, so revoking the grant invalidates everything derived from it.

use crate::d1::{
    Error as D1Error, McpOauthAccessToken, McpOauthClient, McpOauthCode, McpOauthGrant,
    McpOauthRefreshToken, Queries,
};
use crate::mcp::{READ_SCOPE, WRITE_SCOPE, hash_token, normalize_scopes, now, parse_scopes};
use crate::route::verify_credentials;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use d1_orm::DatabaseExecutor;
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use log::error;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use subtle::ConstantTimeEq;
use url::Url;

/// Must not start with `mcp_`, which is the prefix of static tokens.
const ACCESS_TOKEN_PREFIX: &str = "mcpoa_";
const REFRESH_TOKEN_PREFIX: &str = "mcpor_";
const CODE_PREFIX: &str = "mcpoc_";
const CLIENT_ID_PREFIX: &str = "mcp_client_";
const CLIENT_SECRET_PREFIX: &str = "mcpos_";

const CODE_TTL: i64 = 120;
const ACCESS_TOKEN_TTL: i64 = 60 * 60;
const REFRESH_TOKEN_TTL: i64 = 30 * 86_400;
const CONSENT_TTL: i64 = 10 * 60;
/// Expired codes are kept for a while so that replays are still detected.
const CODE_RETENTION: i64 = 86_400;
const UNUSED_CLIENT_TTL: i64 = 86_400;
const STALE_CLIENT_TTL: i64 = 90 * 86_400;
const MAX_UNUSED_CLIENTS: i64 = 100;

const MAX_REGISTRATION_BYTES: usize = 16 * 1024;
const MAX_FORM_BYTES: usize = 32 * 1024;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_BYTES: usize = 2048;
const MAX_CLIENT_NAME_CHARS: usize = 100;

const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";
const PROTECTED_RESOURCE_MCP_PATH: &str = "/.well-known/oauth-protected-resource/mcp";
const SERVER_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
const AUTHORIZE_PATH: &str = "/oauth/authorize";
const TOKEN_PATH: &str = "/oauth/token";
const REGISTER_PATH: &str = "/oauth/register";
const REVOKE_PATH: &str = "/oauth/revoke";

const AUTH_METHOD_NONE: &str = "none";
const AUTH_METHOD_POST: &str = "client_secret_post";

pub struct Config<'a> {
    /// Origin the Worker is served from; also the OAuth issuer.
    pub issuer: &'a str,
    pub auth_secret: &'a str,
    pub auth_username: &'a str,
    pub auth_password: &'a str,
}

pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: &'a str,
    pub content_type: Option<&'a str>,
    pub cookie: Option<&'a str>,
    pub body: &'a [u8],
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    fn new(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![
                ("Content-Type".to_string(), content_type.to_string()),
                ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
            ],
            body,
        }
    }

    fn json(status: u16, body: &Value) -> Self {
        Self::new(status, "application/json", body.to_string().into_bytes())
    }

    fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    fn no_store(self) -> Self {
        self.header("Cache-Control", "no-store")
            .header("Pragma", "no-cache")
    }

    fn redirect(location: String) -> Self {
        Self::new(303, "text/plain; charset=utf-8", vec![])
            .header("Location", location)
            .header("Referrer-Policy", "no-referrer")
            .no_store()
    }

    fn html(status: u16, title: &str, content: &str) -> Self {
        let style_hash = STANDARD.encode(Sha256::digest(PAGE_STYLE.as_bytes()));
        let page = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <meta name=\"robots\" content=\"noindex\">\
             <title>{title} · DictDeck</title><style>{PAGE_STYLE}</style></head>\
             <body><main>{content}</main></body></html>",
            title = escape_html(title),
        );
        // No `form-action`: browsers also apply it to the redirect that follows
        // the form submission, which would block the callback to the client.
        Self::new(status, "text/html; charset=utf-8", page.into_bytes())
            .header(
                "Content-Security-Policy",
                format!(
                    "default-src 'none'; style-src 'sha256-{style_hash}'; \
                     base-uri 'none'; frame-ancestors 'none'"
                ),
            )
            .header("X-Frame-Options", "DENY")
            .header("Referrer-Policy", "no-referrer")
            .no_store()
    }

    fn error_page(status: u16, message: &str) -> Self {
        Self::html(
            status,
            "Authorization error",
            &format!(
                "<p class=\"brand\">DictDeck</p><h1>Authorization error</h1><p>{}</p>",
                escape_html(message)
            ),
        )
    }
}

/// An error returned as JSON from the token, registration and revocation endpoints.
#[derive(Debug)]
struct OauthError {
    status: u16,
    code: &'static str,
    description: String,
}

impl OauthError {
    fn new(code: &'static str, description: impl Into<String>) -> Self {
        Self {
            status: 400,
            code,
            description: description.into(),
        }
    }

    fn invalid_request(description: impl Into<String>) -> Self {
        Self::new("invalid_request", description)
    }

    fn invalid_grant(description: impl Into<String>) -> Self {
        Self::new("invalid_grant", description)
    }

    fn invalid_client() -> Self {
        Self {
            status: 401,
            ..Self::new("invalid_client", "client authentication failed")
        }
    }

    fn server_error(cause: impl std::fmt::Display) -> Self {
        error!("OAuth error: {}", cause);
        Self {
            status: 500,
            ..Self::new("server_error", "internal error")
        }
    }

    fn into_reply(self) -> Reply {
        Reply::json(
            self.status,
            &json!({"error": self.code, "error_description": self.description}),
        )
        .no_store()
    }
}

impl From<D1Error> for OauthError {
    fn from(value: D1Error) -> Self {
        Self::server_error(value)
    }
}

impl From<serde_json::Error> for OauthError {
    fn from(value: serde_json::Error) -> Self {
        Self::server_error(value)
    }
}

type OauthResult<T> = std::result::Result<T, OauthError>;

// --- Routing -----------------------------------------------------------------

pub fn handles(path: &str) -> bool {
    is_cors_path(path) || path == AUTHORIZE_PATH
}

/// OAuth endpoints called by client code. The consent page is only ever
/// navigated to, so it is never exposed cross-origin.
pub fn is_cors_path(path: &str) -> bool {
    matches!(
        path,
        PROTECTED_RESOURCE_PATH
            | PROTECTED_RESOURCE_MCP_PATH
            | SERVER_METADATA_PATH
            | TOKEN_PATH
            | REGISTER_PATH
            | REVOKE_PATH
    )
}

/// CORS headers for a request. None of these endpoints use cookies, so the OAuth
/// ones are open to any origin; `/mcp` is limited to `MCP_ALLOWED_ORIGINS`.
pub fn cors_headers(
    path: &str,
    origin: Option<&str>,
    allowed_origins: &HashSet<String>,
) -> Vec<(String, String)> {
    let (allow_origin, methods) = if is_cors_path(path) {
        ("*", "GET, POST, OPTIONS")
    } else if path == "/mcp" {
        match origin {
            Some(origin) if allowed_origins.contains(origin) => (origin, "POST, OPTIONS"),
            _ => return vec![],
        }
    } else {
        return vec![];
    };
    let mut headers = vec![
        ("Access-Control-Allow-Origin", allow_origin),
        ("Access-Control-Allow-Methods", methods),
        (
            "Access-Control-Allow-Headers",
            "Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id, Last-Event-ID",
        ),
        (
            "Access-Control-Expose-Headers",
            "WWW-Authenticate, MCP-Protocol-Version, Mcp-Session-Id",
        ),
        ("Access-Control-Max-Age", "86400"),
    ];
    if allow_origin != "*" {
        headers.push(("Vary", "Origin"));
    }
    headers
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

pub async fn handle(
    db: &impl DatabaseExecutor,
    config: &Config<'_>,
    request: Request<'_>,
) -> Reply {
    let is_endpoint = matches!(request.path, TOKEN_PATH | REGISTER_PATH | REVOKE_PATH);
    match (request.path, request.method) {
        (PROTECTED_RESOURCE_PATH | PROTECTED_RESOURCE_MCP_PATH, "GET") => {
            Reply::json(200, &protected_resource_metadata(config.issuer))
        }
        (SERVER_METADATA_PATH, "GET") => {
            Reply::json(200, &authorization_server_metadata(config.issuer))
        }
        (AUTHORIZE_PATH, "GET") => authorize_page(db, config, &request).await,
        (AUTHORIZE_PATH, "POST") => authorize_submit(db, config, &request).await,
        (REGISTER_PATH, "POST") => register(db, request.body)
            .await
            .unwrap_or_else(OauthError::into_reply),
        (TOKEN_PATH, "POST") => token(db, config, &request)
            .await
            .unwrap_or_else(OauthError::into_reply),
        (REVOKE_PATH, "POST") => revoke(db, &request)
            .await
            .unwrap_or_else(OauthError::into_reply),
        _ => {
            let allow = match request.path {
                AUTHORIZE_PATH => "GET, POST",
                _ if is_endpoint => "POST",
                _ => "GET",
            };
            Reply::json(405, &json!({"error": "method not allowed"})).header("Allow", allow)
        }
    }
}

// --- Metadata and resource server --------------------------------------------

fn resource_uri(issuer: &str) -> String {
    format!("{issuer}/mcp")
}

fn protected_resource_metadata(issuer: &str) -> Value {
    json!({
        "resource": resource_uri(issuer),
        "authorization_servers": [issuer],
        "scopes_supported": [READ_SCOPE, WRITE_SCOPE],
        "bearer_methods_supported": ["header"],
    })
}

fn authorization_server_metadata(issuer: &str) -> Value {
    json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}{AUTHORIZE_PATH}"),
        "token_endpoint": format!("{issuer}{TOKEN_PATH}"),
        "registration_endpoint": format!("{issuer}{REGISTER_PATH}"),
        "revocation_endpoint": format!("{issuer}{REVOKE_PATH}"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": [AUTH_METHOD_NONE, AUTH_METHOD_POST],
        "revocation_endpoint_auth_methods_supported": [AUTH_METHOD_NONE, AUTH_METHOD_POST],
        "scopes_supported": [READ_SCOPE, WRITE_SCOPE],
        "authorization_response_iss_parameter_supported": true,
    })
}

/// `WWW-Authenticate` value that starts RFC 9728 discovery.
pub fn bearer_challenge(issuer: &str, token_rejected: bool) -> String {
    let error = if token_rejected {
        "error=\"invalid_token\", "
    } else {
        ""
    };
    format!("Bearer {error}resource_metadata=\"{issuer}{PROTECTED_RESOURCE_MCP_PATH}\"")
}

pub fn is_access_token(token: &str) -> bool {
    token.starts_with(ACCESS_TOKEN_PREFIX)
}

/// Returns the scopes of a live access token issued for this server's `/mcp`.
pub async fn authenticate_access_token(
    db: &impl DatabaseExecutor,
    token: &str,
    issuer: &str,
) -> std::result::Result<Option<Vec<String>>, D1Error> {
    let found: Option<McpOauthAccessToken> = db
        .query_first(Queries::FindMcpOauthAccessToken {
            token_hash: &hash_token(token),
            resource: &resource_uri(issuer),
            now: now(),
        })
        .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    db.execute(Queries::TouchMcpOauthGrant {
        now: now(),
        id: &found.grant_id,
    })
    .await?;
    Ok(Some(parse_scopes(&found.scopes)))
}

// --- Settings and maintenance ------------------------------------------------

#[derive(Debug, Serialize)]
pub struct GrantMetadata {
    pub id: String,
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

pub async fn list_grants(
    db: &impl DatabaseExecutor,
) -> std::result::Result<Vec<GrantMetadata>, D1Error> {
    let grants: Vec<McpOauthGrant> = db
        .query_all(Queries::ListMcpOauthGrants { now: now() })
        .await?;
    Ok(grants
        .into_iter()
        .map(|grant| GrantMetadata {
            scopes: parse_scopes(&grant.scopes),
            id: grant.id,
            client_id: grant.client_id,
            client_name: grant.client_name,
            redirect_uri: grant.redirect_uri,
            created_at: grant.created_at,
            last_used_at: grant.last_used_at,
        })
        .collect())
}

pub async fn revoke_grant(
    db: &impl DatabaseExecutor,
    id: &str,
) -> std::result::Result<(), D1Error> {
    db.execute(Queries::RevokeMcpOauthGrant { now: now(), id })
        .await
}

pub async fn cleanup(db: &impl DatabaseExecutor) -> std::result::Result<(), D1Error> {
    let now = now();
    // Grants outlive their tokens and clients outlive their grants.
    db.execute_batch(vec![
        Queries::PruneMcpOauthCodes {
            before: now - CODE_RETENTION,
        },
        Queries::PruneMcpOauthAccessTokens { before: now },
        Queries::PruneMcpOauthRefreshTokens { before: now },
        Queries::PruneMcpOauthGrants {
            before: now - CODE_RETENTION,
        },
        Queries::PruneUnusedMcpOauthClients {
            before: now - UNUSED_CLIENT_TTL,
            keep: MAX_UNUSED_CLIENTS,
        },
        Queries::PruneStaleMcpOauthClients {
            before: now - STALE_CLIENT_TTL,
        },
    ])
    .await
}

// --- Client registration -----------------------------------------------------

#[derive(Debug, Deserialize)]
struct RegistrationRequest {
    #[serde(default)]
    redirect_uris: Vec<String>,
    client_name: Option<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
}

async fn register(db: &impl DatabaseExecutor, body: &[u8]) -> OauthResult<Reply> {
    let invalid_metadata = |message: &str| OauthError::new("invalid_client_metadata", message);

    if body.len() > MAX_REGISTRATION_BYTES {
        return Err(invalid_metadata("registration request is too large"));
    }
    let request: RegistrationRequest = serde_json::from_slice(body)
        .map_err(|_| invalid_metadata("request body must be a JSON object"))?;

    if request.redirect_uris.is_empty() || request.redirect_uris.len() > MAX_REDIRECT_URIS {
        return Err(OauthError::new(
            "invalid_redirect_uri",
            format!("redirect_uris must contain 1 to {MAX_REDIRECT_URIS} entries"),
        ));
    }
    for uri in &request.redirect_uris {
        validate_redirect_uri(uri)
            .map_err(|message| OauthError::new("invalid_redirect_uri", message))?;
    }
    if request
        .grant_types
        .is_some_and(|types| !types.iter().any(|t| t == "authorization_code"))
    {
        return Err(invalid_metadata(
            "grant_types must include authorization_code",
        ));
    }
    if request
        .response_types
        .is_some_and(|types| !types.iter().any(|t| t == "code"))
    {
        return Err(invalid_metadata("response_types must include code"));
    }

    let auth_method = match request.token_endpoint_auth_method.as_deref() {
        None | Some(AUTH_METHOD_NONE) => AUTH_METHOD_NONE,
        Some(AUTH_METHOD_POST) => AUTH_METHOD_POST,
        Some(_) => return Err(invalid_metadata("unsupported token_endpoint_auth_method")),
    };
    let client_secret = match auth_method {
        AUTH_METHOD_POST => Some(random_token(CLIENT_SECRET_PREFIX)?),
        _ => None,
    };
    let client_id = random_token(CLIENT_ID_PREFIX)?;
    let client_name = sanitize_client_name(request.client_name.as_deref());
    let created_at = now();

    db.execute(Queries::InsertMcpOauthClient {
        client_id: &client_id,
        client_name: &client_name,
        client_secret_hash: client_secret.as_deref().map(hash_token).as_deref(),
        redirect_uris: &serde_json::to_string(&request.redirect_uris)?,
        token_endpoint_auth_method: auth_method,
        created_at,
    })
    .await?;
    db.execute(Queries::PruneUnusedMcpOauthClients {
        before: created_at - UNUSED_CLIENT_TTL,
        keep: MAX_UNUSED_CLIENTS,
    })
    .await?;

    let mut response = json!({
        "client_id": client_id,
        "client_id_issued_at": created_at,
        "client_name": client_name,
        "redirect_uris": request.redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": auth_method,
        "scope": format!("{READ_SCOPE} {WRITE_SCOPE}"),
    });
    if let Some(secret) = client_secret {
        response["client_secret"] = json!(secret);
        response["client_secret_expires_at"] = json!(0);
    }
    Ok(Reply::json(201, &response).no_store())
}

fn validate_redirect_uri(uri: &str) -> std::result::Result<Url, &'static str> {
    if uri.len() > MAX_REDIRECT_URI_BYTES {
        return Err("redirect URI is too long");
    }
    // The URL parser silently drops some of these, so reject them up front.
    if !uri.is_ascii() || uri.contains(|c: char| c.is_ascii_control() || c == ' ' || c == '\\') {
        return Err("redirect URI contains invalid characters");
    }
    let url = Url::parse(uri).map_err(|_| "redirect URI is not a valid URL")?;
    if url.fragment().is_some() {
        return Err("redirect URI must not contain a fragment");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("redirect URI must not contain credentials");
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback(&url) => Ok(url),
        _ => Err("redirect URI must use https or a loopback address"),
    }
}

fn is_loopback(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

fn sanitize_client_name(name: Option<&str>) -> String {
    let name: String = name
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_CLIENT_NAME_CHARS)
        .collect();
    match name.trim() {
        "" => "MCP client".to_string(),
        name => name.to_string(),
    }
}

// --- Authorization endpoint --------------------------------------------------

/// A validated authorization request. It travels through the consent form as a
/// signed token, which doubles as the per-request CSRF token.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ConsentRequest {
    exp: i64,
    /// Hash of the browser-bound cookie value.
    nonce_hash: String,
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scopes: Vec<String>,
    state: Option<String>,
    resource: String,
}

const CREDENTIALS_NOT_CONFIGURED: &str =
    "AUTH_USERNAME and AUTH_PASSWORD must be configured before apps can be authorized.";

async fn authorize_page(
    db: &impl DatabaseExecutor,
    config: &Config<'_>,
    request: &Request<'_>,
) -> Reply {
    if config.auth_username.is_empty() || config.auth_password.is_empty() {
        return Reply::error_page(503, CREDENTIALS_NOT_CONFIGURED);
    }
    let params = match Params::parse(request.query.as_bytes()) {
        Ok(params) => params,
        Err(error) => return Reply::error_page(400, &error.description),
    };

    // Until the client and its redirect URI are verified, errors must not redirect.
    let (client, redirect_uri) =
        match verified_client(db, params.get("client_id"), params.get("redirect_uri")).await {
            Ok(verified) => verified,
            Err(reply) => return reply,
        };

    let state = params.get("state").map(str::to_string);
    let consent = match validate_authorization(&params, config.issuer) {
        Ok((code_challenge, scopes)) => ConsentRequest {
            exp: 0,
            nonce_hash: String::new(),
            client_id: client.client_id.clone(),
            redirect_uri: params.get("redirect_uri").unwrap_or_default().to_string(),
            code_challenge,
            scopes,
            state,
            resource: resource_uri(config.issuer),
        },
        Err(error) => {
            return Reply::redirect(error_redirect(
                redirect_uri,
                &error,
                state.as_deref(),
                config.issuer,
            ));
        }
    };
    render_consent(config, request, &client, &redirect_uri, consent, None, None)
}

async fn authorize_submit(
    db: &impl DatabaseExecutor,
    config: &Config<'_>,
    request: &Request<'_>,
) -> Reply {
    if config.auth_username.is_empty() || config.auth_password.is_empty() {
        return Reply::error_page(503, CREDENTIALS_NOT_CONFIGURED);
    }
    if !is_form(request) {
        return Reply::error_page(400, "Invalid form submission.");
    }
    let form: Vec<(String, String)> = url::form_urlencoded::parse(request.body)
        .into_owned()
        .collect();
    let field = |name: &str| {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    };

    let cookie = cookie_value(request.cookie, cookie_name(config.issuer));
    let Some(consent) = open_consent(config, field("request"), cookie) else {
        return Reply::error_page(
            400,
            "This authorization request is invalid or has expired. Please start again from your app.",
        );
    };
    // The registration may have been removed while the page was open.
    let (client, redirect_uri) =
        match verified_client(db, Some(&consent.client_id), Some(&consent.redirect_uri)).await {
            Ok(verified) => verified,
            Err(reply) => return reply,
        };

    if field("action") != "approve" {
        let error = OauthError::new("access_denied", "the owner denied the request");
        return Reply::redirect(error_redirect(
            redirect_uri,
            &error,
            consent.state.as_deref(),
            config.issuer,
        ));
    }

    // The owner can narrow the requested scopes but never widen them.
    let approved: Vec<String> = consent
        .scopes
        .iter()
        .filter(|scope| form.iter().any(|(k, v)| k == "scope" && v == *scope))
        .cloned()
        .collect();
    let problem = if !verify_credentials(
        config.auth_username,
        config.auth_password,
        field("username"),
        field("password"),
    ) {
        Some((401, "Invalid username or password."))
    } else if approved.is_empty() {
        Some((400, "Select at least one permission."))
    } else {
        None
    };
    if let Some(problem) = problem {
        return render_consent(
            config,
            request,
            &client,
            &redirect_uri,
            consent,
            Some(&approved),
            Some(problem),
        );
    }

    match issue_code(db, &client, &consent, &approved).await {
        Ok(code) => Reply::redirect(authorization_redirect(
            redirect_uri,
            &[("code", &code)],
            consent.state.as_deref(),
            config.issuer,
        )),
        Err(error) => Reply::redirect(error_redirect(
            redirect_uri,
            &error,
            consent.state.as_deref(),
            config.issuer,
        )),
    }
}

async fn verified_client(
    db: &impl DatabaseExecutor,
    client_id: Option<&str>,
    redirect_uri: Option<&str>,
) -> std::result::Result<(McpOauthClient, Url), Reply> {
    let client_id = client_id.ok_or_else(|| Reply::error_page(400, "client_id is required."))?;
    let client = db
        .query_first::<McpOauthClient, _>(Queries::GetMcpOauthClient { client_id })
        .await
        .map_err(|e| {
            error!("OAuth error: {}", e);
            Reply::error_page(500, "Internal error.")
        })?
        .ok_or_else(|| Reply::error_page(400, "Unknown client. Please reconnect your app."))?;
    let redirect_uri =
        redirect_uri.ok_or_else(|| Reply::error_page(400, "redirect_uri is required."))?;
    // Exact string comparison, no normalization.
    let registered: Vec<String> = serde_json::from_str(&client.redirect_uris).unwrap_or_default();
    if !registered.iter().any(|uri| uri == redirect_uri) {
        return Err(Reply::error_page(
            400,
            "redirect_uri is not registered for this client.",
        ));
    }
    let url =
        validate_redirect_uri(redirect_uri).map_err(|message| Reply::error_page(400, message))?;
    Ok((client, url))
}

/// Returns the PKCE challenge and the normalized scopes.
fn validate_authorization(params: &Params, issuer: &str) -> OauthResult<(String, Vec<String>)> {
    match params.get("response_type") {
        Some("code") => {}
        Some(_) => {
            return Err(OauthError::new(
                "unsupported_response_type",
                "response_type must be code",
            ));
        }
        None => return Err(OauthError::invalid_request("response_type is required")),
    }
    if params.get("code_challenge_method") != Some("S256") {
        return Err(OauthError::invalid_request(
            "code_challenge_method must be S256",
        ));
    }
    let challenge = params.get("code_challenge").unwrap_or_default();
    if URL_SAFE_NO_PAD
        .decode(challenge)
        .map(|digest| digest.len())
        .ok()
        != Some(32)
    {
        return Err(OauthError::invalid_request(
            "code_challenge must be a base64url-encoded SHA-256 digest",
        ));
    }
    check_resource(params, issuer)?;
    Ok((
        challenge.to_string(),
        requested_scopes(params)?.unwrap_or_else(|| vec![READ_SCOPE.to_string()]),
    ))
}

fn requested_scopes(params: &Params) -> OauthResult<Option<Vec<String>>> {
    match params.get("scope").map(str::trim) {
        None | Some("") => Ok(None),
        Some(scope) => normalize_scopes(scope.split(' ').map(str::to_string).collect())
            .map(Some)
            .map_err(|message| OauthError::new("invalid_scope", message)),
    }
}

/// RFC 8707: the only resource tokens can be requested for is `/mcp`.
fn check_resource(params: &Params, issuer: &str) -> OauthResult<()> {
    let Some(resource) = params.get("resource") else {
        return Ok(());
    };
    let matches = Url::parse(resource)
        .is_ok_and(|url| url.as_str().trim_end_matches('/') == resource_uri(issuer));
    if matches {
        Ok(())
    } else {
        Err(OauthError::new(
            "invalid_target",
            "resource does not identify this server's MCP endpoint",
        ))
    }
}

async fn issue_code(
    db: &impl DatabaseExecutor,
    client: &McpOauthClient,
    consent: &ConsentRequest,
    scopes: &[String],
) -> OauthResult<String> {
    let code = random_token(CODE_PREFIX)?;
    let grant_id = random_token("grant_")?;
    let scopes = serde_json::to_string(scopes)?;
    let now = now();
    db.execute(Queries::InsertMcpOauthGrant {
        id: &grant_id,
        client_id: &client.client_id,
        client_name: &client.client_name,
        redirect_uri: &consent.redirect_uri,
        scopes: &scopes,
        created_at: now,
    })
    .await?;
    db.execute(Queries::InsertMcpOauthCode {
        code_hash: &hash_token(&code),
        grant_id: &grant_id,
        client_id: &client.client_id,
        redirect_uri: &consent.redirect_uri,
        code_challenge: &consent.code_challenge,
        scopes: &scopes,
        resource: &consent.resource,
        expires_at: now + CODE_TTL,
    })
    .await?;
    db.execute(Queries::TouchMcpOauthClient {
        now,
        client_id: &client.client_id,
    })
    .await?;
    Ok(code)
}

fn authorization_redirect(
    mut redirect_uri: Url,
    params: &[(&str, &str)],
    state: Option<&str>,
    issuer: &str,
) -> String {
    {
        let mut query = redirect_uri.query_pairs_mut();
        query.extend_pairs(params);
        if let Some(state) = state {
            query.append_pair("state", state);
        }
        query.append_pair("iss", issuer);
    }
    redirect_uri.into()
}

fn error_redirect(
    redirect_uri: Url,
    error: &OauthError,
    state: Option<&str>,
    issuer: &str,
) -> String {
    authorization_redirect(
        redirect_uri,
        &[
            ("error", error.code),
            ("error_description", &error.description),
        ],
        state,
        issuer,
    )
}

// --- Consent page ------------------------------------------------------------

/// `__Host-` cookies require HTTPS, which local development does not have.
fn cookie_name(issuer: &str) -> &'static str {
    if issuer.starts_with("https://") {
        "__Host-dictdeck_oauth"
    } else {
        "dictdeck_oauth"
    }
}

fn cookie_value<'a>(header: Option<&'a str>, name: &str) -> Option<&'a str> {
    header?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
        .filter(|value| {
            URL_SAFE_NO_PAD
                .decode(value)
                .is_ok_and(|nonce| nonce.len() == 32)
        })
}

/// Derived from `AUTH_SECRET` but distinct from it, so that consent tokens and
/// login JWTs can never be used in place of each other.
fn consent_key(auth_secret: &str) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(b"dictdeck-oauth-consent\0");
    hasher.update(auth_secret.as_bytes());
    hasher.finalize().to_vec()
}

fn seal_consent(config: &Config<'_>, consent: &ConsentRequest) -> OauthResult<String> {
    let key = EncodingKey::from_secret(&consent_key(config.auth_secret))
        .map_err(OauthError::server_error)?;
    encode(&Header::default(), consent, &key).map_err(OauthError::server_error)
}

fn open_consent(config: &Config<'_>, token: &str, cookie: Option<&str>) -> Option<ConsentRequest> {
    let key = DecodingKey::from_secret(&consent_key(config.auth_secret)).ok()?;
    let consent = decode::<ConsentRequest>(token, &key, &Validation::default())
        .ok()?
        .claims;
    let nonce_matches: bool = hash_token(cookie?)
        .as_bytes()
        .ct_eq(consent.nonce_hash.as_bytes())
        .into();
    (nonce_matches && consent.resource == resource_uri(config.issuer)).then_some(consent)
}

fn render_consent(
    config: &Config<'_>,
    request: &Request<'_>,
    client: &McpOauthClient,
    redirect_uri: &Url,
    mut consent: ConsentRequest,
    selected: Option<&[String]>,
    problem: Option<(u16, &str)>,
) -> Reply {
    // Reuse the cookie so that several consent pages can be open at once.
    let name = cookie_name(config.issuer);
    let nonce = match cookie_value(request.cookie, name) {
        Some(nonce) => Ok(nonce.to_string()),
        None => random_token(""),
    };
    let sealed = nonce.and_then(|nonce| {
        consent.exp = now() + CONSENT_TTL;
        consent.nonce_hash = hash_token(&nonce);
        Ok((seal_consent(config, &consent)?, nonce))
    });
    let Ok((token, nonce)) = sealed else {
        return Reply::error_page(500, "Internal error.");
    };

    let scopes: String = consent
        .scopes
        .iter()
        .map(|scope| {
            let label = if scope == WRITE_SCOPE {
                "Add, edit and delete saved words"
            } else {
                "Search and read saved words"
            };
            let checked = selected.is_none_or(|selected| selected.contains(scope));
            format!(
                "<label class=\"scope\"><input type=\"checkbox\" name=\"scope\" value=\"{scope}\"{checked}>\
                 <span>{label}<code>{scope}</code></span></label>",
                scope = escape_html(scope),
                checked = if checked { " checked" } else { "" },
            )
        })
        .collect();
    let (status, alert) = match problem {
        Some((status, message)) => (
            status,
            format!(
                "<p class=\"alert\" role=\"alert\">{}</p>",
                escape_html(message)
            ),
        ),
        None => (200, String::new()),
    };
    let destination = match redirect_uri.port() {
        Some(port) => format!("{}:{port}", redirect_uri.host_str().unwrap_or_default()),
        None => redirect_uri.host_str().unwrap_or_default().to_string(),
    };
    let destination_note = if is_loopback(redirect_uri) {
        " (an app on this device)"
    } else {
        ""
    };
    let content = format!(
        "<p class=\"brand\">DictDeck</p>\
         <h1>Authorize <q>{client}</q>?</h1>\
         <p>This app wants to access your dictionary. You will be sent to \
         <strong>{destination}</strong>{destination_note}. The app name is self-reported, \
         so only continue if you started this request.</p>{alert}\
         <form method=\"post\" action=\"{AUTHORIZE_PATH}\">\
         <input type=\"hidden\" name=\"request\" value=\"{token}\">\
         <fieldset><legend>Permissions</legend>{scopes}</fieldset>\
         <label>Username<input name=\"username\" autocomplete=\"username\" autocapitalize=\"none\" required></label>\
         <label>Password<input type=\"password\" name=\"password\" autocomplete=\"current-password\" required></label>\
         <div class=\"actions\">\
         <button name=\"action\" value=\"approve\">Authorize</button>\
         <button class=\"secondary\" name=\"action\" value=\"deny\" formnovalidate>Deny</button>\
         </div></form>",
        client = escape_html(&client.client_name),
        destination = escape_html(&destination),
        token = escape_html(&token),
    );
    let secure = if config.issuer.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    Reply::html(status, "Authorize app", &content).header(
        "Set-Cookie",
        format!("{name}={nonce}; Path=/; Max-Age={CONSENT_TTL}; HttpOnly; SameSite=Strict{secure}"),
    )
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// Colors mirror web/src/design-system/tokens.css.
const PAGE_STYLE: &str = "\
:root{color-scheme:light dark;--bg:#f7f5ef;--surface:#fdfcf9;--border:#d1c9b9;--text:#1e211d;--muted:#6c6a60;--accent:#127a61;--danger:#c03e44}\
@media(prefers-color-scheme:dark){:root{--bg:#131412;--surface:#1b1d1a;--border:#43473f;--text:#f0eee7;--muted:#9a988e;--accent:#2f9d80;--danger:#e5757a}}\
*{box-sizing:border-box}\
body{margin:0;min-height:100vh;display:grid;place-items:center;padding:24px 16px;background:var(--bg);color:var(--text);font:15px/1.55 Inter,system-ui,sans-serif}\
main{width:100%;max-width:420px;padding:28px;background:var(--surface);border:1px solid var(--border);border-radius:18px}\
.brand{margin:0;color:var(--accent);font-weight:600}\
h1{margin:6px 0 12px;font:600 24px/1.3 Newsreader,Georgia,serif;overflow-wrap:anywhere}\
p{margin:0 0 16px;color:var(--muted);overflow-wrap:anywhere}\
strong{color:var(--text)}\
.alert{color:var(--danger)}\
fieldset{margin:0 0 16px;padding:10px 14px;border:1px solid var(--border);border-radius:12px}\
legend{padding:0 6px;color:var(--muted);font-size:13px}\
label{display:block;margin-bottom:14px;font-size:14px}\
.scope{display:flex;gap:10px;align-items:flex-start;margin:6px 0}\
.scope input{margin-top:4px;accent-color:var(--accent)}\
code{display:block;color:var(--muted);font-size:12px}\
input:not([type=checkbox]){display:block;width:100%;margin-top:4px;padding:9px 11px;border:1px solid var(--border);border-radius:8px;background:var(--bg);color:inherit;font:inherit}\
.actions{display:flex;gap:10px;margin-top:20px}\
button{flex:1;padding:10px;border:1px solid var(--accent);border-radius:8px;background:var(--accent);color:#fff;font:inherit;font-weight:600;cursor:pointer}\
.secondary{background:transparent;border-color:var(--border);color:inherit}";

// --- Token and revocation endpoints ------------------------------------------

async fn token(
    db: &impl DatabaseExecutor,
    config: &Config<'_>,
    request: &Request<'_>,
) -> OauthResult<Reply> {
    let params = form_params(request)?;
    let client = authenticate_client(db, &params).await?;
    check_resource(&params, config.issuer)?;
    match params.require("grant_type")? {
        "authorization_code" => exchange_code(db, config, &client, &params).await,
        "refresh_token" => refresh(db, config, &client, &params).await,
        _ => Err(OauthError::new(
            "unsupported_grant_type",
            "grant_type must be authorization_code or refresh_token",
        )),
    }
}

async fn authenticate_client(
    db: &impl DatabaseExecutor,
    params: &Params,
) -> OauthResult<McpOauthClient> {
    let client = db
        .query_first::<McpOauthClient, _>(Queries::GetMcpOauthClient {
            client_id: params.require("client_id")?,
        })
        .await?
        .ok_or_else(OauthError::invalid_client)?;
    if client.token_endpoint_auth_method == AUTH_METHOD_NONE {
        return Ok(client);
    }
    let presented = hash_token(params.get("client_secret").unwrap_or_default());
    let matches: bool = client
        .client_secret_hash
        .as_deref()
        .is_some_and(|expected| presented.as_bytes().ct_eq(expected.as_bytes()).into());
    if matches {
        Ok(client)
    } else {
        Err(OauthError::invalid_client())
    }
}

async fn exchange_code(
    db: &impl DatabaseExecutor,
    config: &Config<'_>,
    client: &McpOauthClient,
    params: &Params,
) -> OauthResult<Reply> {
    let code_hash = hash_token(params.require("code")?);
    let redirect_uri = params.require("redirect_uri")?;
    let verifier = params.require("code_verifier")?;

    let consumed: Option<McpOauthCode> = db
        .query_first(Queries::ConsumeMcpOauthCode {
            now: now(),
            code_hash: &code_hash,
            client_id: &client.client_id,
        })
        .await?;
    let Some(code) = consumed else {
        // A second use means the code leaked: drop whatever the first use obtained.
        let replayed: Option<McpOauthCode> = db
            .query_first(Queries::GetMcpOauthCode {
                code_hash: &code_hash,
                client_id: &client.client_id,
            })
            .await?;
        if let Some(code) = replayed {
            revoke_grant(db, &code.grant_id).await?;
        }
        return Err(OauthError::invalid_grant("authorization code is invalid"));
    };

    if code.expires_at <= now() {
        return Err(OauthError::invalid_grant("authorization code has expired"));
    }
    if code.redirect_uri != redirect_uri {
        return Err(OauthError::invalid_grant("redirect_uri does not match"));
    }
    if code.resource != resource_uri(config.issuer) {
        return Err(OauthError::invalid_grant("resource does not match"));
    }
    if !verify_pkce(verifier, &code.code_challenge) {
        return Err(OauthError::invalid_grant("code_verifier does not match"));
    }
    let refresh_id = random_token("refresh_")?;
    let source = TokenSource {
        grant_id: &code.grant_id,
        client_id: &client.client_id,
        resource: &code.resource,
    };
    issue_tokens(db, &source, &refresh_id, &code.scopes, &code.scopes).await
}

async fn refresh(
    db: &impl DatabaseExecutor,
    config: &Config<'_>,
    client: &McpOauthClient,
    params: &Params,
) -> OauthResult<Reply> {
    let invalid = || OauthError::invalid_grant("refresh token is invalid");
    let stored: McpOauthRefreshToken = db
        .query_first(Queries::GetMcpOauthRefreshToken {
            token_hash: &hash_token(params.require("refresh_token")?),
            client_id: &client.client_id,
        })
        .await?
        .ok_or_else(invalid)?;
    if stored.resource != resource_uri(config.issuer) || stored.expires_at <= now() {
        return Err(invalid());
    }
    let scopes = match requested_scopes(params)? {
        None => stored.scopes.clone(),
        Some(requested) => {
            let granted = parse_scopes(&stored.scopes);
            if !requested.iter().all(|scope| granted.contains(scope)) {
                return Err(OauthError::new(
                    "invalid_scope",
                    "scope exceeds the original grant",
                ));
            }
            serde_json::to_string(&requested)?
        }
    };

    let refresh_id = random_token("refresh_")?;
    let rotated: Option<McpOauthRefreshToken> = db
        .query_first(Queries::RotateMcpOauthRefreshToken {
            now: now(),
            replaced_by: &refresh_id,
            id: &stored.id,
        })
        .await?;
    if rotated.is_none() {
        // Reuse of a rotated token: either side may be an attacker, so end the grant.
        revoke_grant(db, &stored.grant_id).await?;
        return Err(invalid());
    }
    let source = TokenSource {
        grant_id: &stored.grant_id,
        client_id: &client.client_id,
        resource: &stored.resource,
    };
    issue_tokens(db, &source, &refresh_id, &scopes, &stored.scopes).await
}

struct TokenSource<'a> {
    grant_id: &'a str,
    client_id: &'a str,
    resource: &'a str,
}

async fn issue_tokens(
    db: &impl DatabaseExecutor,
    source: &TokenSource<'_>,
    refresh_id: &str,
    access_scopes: &str,
    refresh_scopes: &str,
) -> OauthResult<Reply> {
    let access_token = random_token(ACCESS_TOKEN_PREFIX)?;
    let refresh_token = random_token(REFRESH_TOKEN_PREFIX)?;
    let access_id = random_token("access_")?;
    let access_hash = hash_token(&access_token);
    let refresh_hash = hash_token(&refresh_token);
    let created_at = now();
    db.execute_batch(vec![
        Queries::InsertMcpOauthAccessToken {
            id: &access_id,
            token_hash: &access_hash,
            grant_id: source.grant_id,
            client_id: source.client_id,
            scopes: access_scopes,
            resource: source.resource,
            created_at,
            expires_at: created_at + ACCESS_TOKEN_TTL,
        },
        Queries::InsertMcpOauthRefreshToken {
            id: refresh_id,
            token_hash: &refresh_hash,
            grant_id: source.grant_id,
            client_id: source.client_id,
            scopes: refresh_scopes,
            resource: source.resource,
            created_at,
            expires_at: created_at + REFRESH_TOKEN_TTL,
        },
        Queries::TouchMcpOauthClient {
            now: created_at,
            client_id: source.client_id,
        },
    ])
    .await?;
    Ok(Reply::json(
        200,
        &json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": ACCESS_TOKEN_TTL,
            "refresh_token": refresh_token,
            "scope": parse_scopes(access_scopes).join(" "),
        }),
    )
    .no_store())
}

/// RFC 7009. Unknown tokens, and tokens of other clients, are reported as success.
async fn revoke(db: &impl DatabaseExecutor, request: &Request<'_>) -> OauthResult<Reply> {
    let params = form_params(request)?;
    let client = authenticate_client(db, &params).await?;
    let token_hash = hash_token(params.require("token")?);

    let refresh_token: Option<McpOauthRefreshToken> = db
        .query_first(Queries::GetMcpOauthRefreshToken {
            token_hash: &token_hash,
            client_id: &client.client_id,
        })
        .await?;
    match refresh_token {
        Some(token) => revoke_grant(db, &token.grant_id).await?,
        None => {
            db.execute(Queries::RevokeMcpOauthAccessToken {
                now: now(),
                token_hash: &token_hash,
                client_id: &client.client_id,
            })
            .await?
        }
    }
    Ok(Reply::json(200, &json!({})).no_store())
}

fn verify_pkce(verifier: &str, challenge: &str) -> bool {
    let well_formed = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b));
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let matches: bool = computed.as_bytes().ct_eq(challenge.as_bytes()).into();
    well_formed && matches
}

// --- Helpers -----------------------------------------------------------------

/// Decoded parameters. OAuth forbids repeating a parameter; empty ones count as absent.
#[derive(Debug)]
struct Params(Vec<(String, String)>);

impl Params {
    fn parse(input: &[u8]) -> OauthResult<Self> {
        let params: Vec<(String, String)> = url::form_urlencoded::parse(input)
            .into_owned()
            .filter(|(_, value)| !value.is_empty())
            .collect();
        let mut seen = HashSet::new();
        if !params.iter().all(|(key, _)| seen.insert(key)) {
            return Err(OauthError::invalid_request(
                "parameters must not be repeated",
            ));
        }
        Ok(Self(params))
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn require(&self, name: &str) -> OauthResult<&str> {
        self.get(name)
            .ok_or_else(|| OauthError::invalid_request(format!("{name} is required")))
    }
}

fn is_form(request: &Request<'_>) -> bool {
    request.body.len() <= MAX_FORM_BYTES
        && request.content_type.is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
}

fn form_params(request: &Request<'_>) -> OauthResult<Params> {
    if !is_form(request) {
        return Err(OauthError::invalid_request(
            "request body must be application/x-www-form-urlencoded",
        ));
    }
    Params::parse(request.body)
}

fn random_token(prefix: &str) -> OauthResult<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(OauthError::server_error)?;
    Ok(format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use d1_orm::sqlite::SqliteExecutor;

    const ISSUER: &str = "https://dict.example";
    const REDIRECT: &str = "https://client.example/callback?x=1";
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const FORM: &str = "application/x-www-form-urlencoded";
    const COOKIE: &str = "__Host-dictdeck_oauth";

    fn config() -> Config<'static> {
        Config {
            issuer: ISSUER,
            auth_secret: "secret",
            auth_username: "owner",
            auth_password: "password",
        }
    }

    async fn database() -> SqliteExecutor {
        let db = SqliteExecutor::new_in_memory().unwrap();
        // rusqlite runs one statement at a time, unlike some of the older steps.
        let migrations = crate::d1::migrations().split_off(8);
        d1_orm::migrate(&db, migrations, None, None::<fn(&str)>)
            .await
            .unwrap();
        db
    }

    fn encode_form(fields: &[(&str, &str)]) -> String {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish()
    }

    fn body_json(reply: &Reply) -> Value {
        serde_json::from_slice(&reply.body).unwrap()
    }

    fn header<'a>(reply: &'a Reply, name: &str) -> &'a str {
        reply
            .headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    }

    async fn get(db: &SqliteExecutor, config: &Config<'_>, query: &[(&str, &str)]) -> Reply {
        let request = Request {
            method: "GET",
            path: AUTHORIZE_PATH,
            query: &encode_form(query),
            content_type: None,
            cookie: None,
            body: &[],
        };
        handle(db, config, request).await
    }

    async fn post(
        db: &SqliteExecutor,
        path: &str,
        cookie: Option<&str>,
        fields: &[(&str, &str)],
    ) -> Reply {
        let body = encode_form(fields);
        let request = Request {
            method: "POST",
            path,
            query: "",
            content_type: Some(FORM),
            cookie,
            body: body.as_bytes(),
        };
        handle(db, &config(), request).await
    }

    async fn register_with(db: &SqliteExecutor, body: Value) -> Reply {
        register(db, body.to_string().as_bytes())
            .await
            .unwrap_or_else(OauthError::into_reply)
    }

    async fn client_id(db: &SqliteExecutor) -> String {
        let reply = register_with(
            db,
            json!({"client_name": "<b>App</b>", "redirect_uris": [REDIRECT]}),
        )
        .await;
        assert_eq!(reply.status, 201);
        body_json(&reply)["client_id"].as_str().unwrap().to_string()
    }

    fn authorize_query<'a>(client_id: &'a str, scope: &'a str) -> Vec<(&'a str, &'a str)> {
        vec![
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", REDIRECT),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
            ("scope", scope),
            ("state", "a b&c"),
            ("resource", "https://dict.example/mcp"),
        ]
    }

    /// Opens the consent page and returns its cookie and signed request.
    async fn open_page(db: &SqliteExecutor, client_id: &str, scope: &str) -> (String, String) {
        let reply = get(db, &config(), &authorize_query(client_id, scope)).await;
        assert_eq!(reply.status, 200);
        let cookie = header(&reply, "Set-Cookie")
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let html = String::from_utf8(reply.body).unwrap();
        let token = html.split("name=\"request\" value=\"").nth(1).unwrap();
        let token = token.split('"').next().unwrap().to_string();
        (cookie, token)
    }

    fn redirect_param(reply: &Reply, name: &str) -> Option<String> {
        assert_eq!(reply.status, 303);
        Url::parse(header(reply, "Location"))
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    async fn approve(db: &SqliteExecutor, client_id: &str, scopes: &[&str]) -> String {
        let (cookie, token) = open_page(db, client_id, &scopes.join(" ")).await;
        let mut fields = vec![
            ("request", token.as_str()),
            ("username", "owner"),
            ("password", "password"),
            ("action", "approve"),
        ];
        fields.extend(scopes.iter().map(|scope| ("scope", *scope)));
        let reply = post(db, AUTHORIZE_PATH, Some(&cookie), &fields).await;
        assert_eq!(redirect_param(&reply, "state").unwrap(), "a b&c");
        assert_eq!(redirect_param(&reply, "x").unwrap(), "1");
        assert_eq!(redirect_param(&reply, "iss").unwrap(), ISSUER);
        redirect_param(&reply, "code").unwrap()
    }

    async fn exchange(db: &SqliteExecutor, client_id: &str, code: &str, verifier: &str) -> Reply {
        let fields = [
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("redirect_uri", REDIRECT),
            ("code_verifier", verifier),
        ];
        post(db, TOKEN_PATH, None, &fields).await
    }

    async fn refresh_with(db: &SqliteExecutor, client_id: &str, token: &str, scope: &str) -> Reply {
        let fields = [
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", token),
            ("scope", scope),
        ];
        post(db, TOKEN_PATH, None, &fields).await
    }

    fn tokens(reply: &Reply) -> (String, String) {
        assert_eq!(reply.status, 200, "{}", body_json(reply));
        let body = body_json(reply);
        (
            body["access_token"].as_str().unwrap().to_string(),
            body["refresh_token"].as_str().unwrap().to_string(),
        )
    }

    async fn scopes_of(db: &SqliteExecutor, token: &str) -> Option<Vec<String>> {
        authenticate_access_token(db, token, ISSUER).await.unwrap()
    }

    #[test]
    fn pkce_accepts_only_the_matching_verifier() {
        // RFC 7636, appendix B.
        assert!(verify_pkce(VERIFIER, CHALLENGE));
        assert!(!verify_pkce(&VERIFIER.replace('d', "e"), CHALLENGE));
        assert!(!verify_pkce(CHALLENGE, CHALLENGE), "plain is not accepted");
        let short = "short";
        let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(short));
        assert!(!verify_pkce(short, &digest));
    }

    #[test]
    fn redirect_uris_must_be_https_or_loopback() {
        for uri in [
            "https://client.example/cb",
            "http://localhost:3000/cb",
            "http://127.0.0.1/cb",
            "http://[::1]:8080/cb",
        ] {
            assert!(validate_redirect_uri(uri).is_ok(), "{uri}");
        }
        for uri in [
            "http://client.example/cb",
            "http://localhost.evil.example/cb",
            "http://127.0.0.1.evil.example/cb",
            "https://user:pass@client.example/cb",
            "https://localhost@evil.example/cb",
            "https://client.example/cb#fragment",
            "https://client.example\\@evil.example/cb",
            "https://client.example/\r\nX: y",
            "javascript:alert(1)",
            "data:text/html,x",
            "myapp://callback",
            "/relative",
            "",
        ] {
            assert!(validate_redirect_uri(uri).is_err(), "{uri}");
        }
    }

    #[test]
    fn metadata_and_challenge_point_at_each_other() {
        let resource = protected_resource_metadata(ISSUER);
        assert_eq!(resource["resource"], "https://dict.example/mcp");
        assert_eq!(resource["authorization_servers"][0], ISSUER);
        let server = authorization_server_metadata(ISSUER);
        assert_eq!(server["issuer"], ISSUER);
        assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(
            bearer_challenge(ISSUER, false),
            "Bearer resource_metadata=\"https://dict.example/.well-known/oauth-protected-resource/mcp\""
        );
        assert!(bearer_challenge(ISSUER, true).contains("error=\"invalid_token\""));
    }

    #[test]
    fn cors_is_open_for_oauth_and_allowlisted_for_mcp() {
        let allowed = HashSet::from(["https://ok.example".to_string()]);
        let allow_origin = |path: &str, origin: &str| {
            cors_headers(path, Some(origin), &allowed)
                .into_iter()
                .find(|(name, _)| name == "Access-Control-Allow-Origin")
                .map(|(_, value)| value)
        };
        assert_eq!(
            allow_origin(TOKEN_PATH, "https://any.example").as_deref(),
            Some("*")
        );
        assert_eq!(
            allow_origin("/mcp", "https://ok.example").as_deref(),
            Some("https://ok.example")
        );
        assert_eq!(allow_origin("/mcp", "https://any.example"), None);
        assert_eq!(allow_origin(AUTHORIZE_PATH, "https://ok.example"), None);
        assert_eq!(allow_origin("/word/list", "https://ok.example"), None);
    }

    #[test]
    fn access_tokens_are_distinguishable_from_static_tokens() {
        assert!(is_access_token(&random_token(ACCESS_TOKEN_PREFIX).unwrap()));
        assert!(!is_access_token("mcp_oa_static"));
    }

    #[tokio::test]
    async fn registration_validates_metadata() {
        let db = database().await;
        for body in [
            json!({}),
            json!({"redirect_uris": ["http://evil.example"]}),
            json!({"redirect_uris": [REDIRECT, "http://evil.example"]}),
            json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_method": "private_key_jwt"}),
            json!({"redirect_uris": [REDIRECT], "grant_types": ["implicit"]}),
            json!({"redirect_uris": [REDIRECT], "response_types": ["token"]}),
        ] {
            assert_eq!(register_with(&db, body).await.status, 400);
        }
        let public = body_json(&register_with(&db, json!({"redirect_uris": [REDIRECT]})).await);
        assert_eq!(public["token_endpoint_auth_method"], "none");
        assert!(public.get("client_secret").is_none());
    }

    #[tokio::test]
    async fn registration_evicts_the_oldest_unapproved_clients() {
        let db = database().await;
        let approved = client_id(&db).await;
        approve(&db, &approved, &[READ_SCOPE]).await;
        let oldest = client_id(&db).await;
        for _ in 0..MAX_UNUSED_CLIENTS {
            client_id(&db).await;
        }
        let exists = async |id: &str| {
            db.query_first::<McpOauthClient, _>(Queries::GetMcpOauthClient { client_id: id })
                .await
                .unwrap()
                .is_some()
        };
        assert!(exists(&approved).await);
        assert!(!exists(&oldest).await);
    }

    #[tokio::test]
    async fn confidential_clients_must_present_their_secret() {
        let db = database().await;
        let registered = body_json(
            &register_with(
                &db,
                json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_method": "client_secret_post"}),
            )
            .await,
        );
        let id = registered["client_id"].as_str().unwrap();
        let secret = registered["client_secret"].as_str().unwrap();
        let code = approve(&db, id, &[READ_SCOPE]).await;

        let reply = exchange(&db, id, &code, VERIFIER).await;
        assert_eq!(reply.status, 401);
        assert_eq!(body_json(&reply)["error"], "invalid_client");

        let fields = [
            ("grant_type", "authorization_code"),
            ("client_id", id),
            ("client_secret", secret),
            ("code", &code),
            ("redirect_uri", REDIRECT),
            ("code_verifier", VERIFIER),
        ];
        tokens(&post(&db, TOKEN_PATH, None, &fields).await);
    }

    #[tokio::test]
    async fn authorization_fails_closed_without_credentials() {
        let db = database().await;
        let id = client_id(&db).await;
        for (auth_username, auth_password) in [("", ""), ("owner", ""), ("", "password")] {
            let config = Config {
                auth_username,
                auth_password,
                ..config()
            };
            let reply = get(&db, &config, &authorize_query(&id, READ_SCOPE)).await;
            assert_eq!(reply.status, 503);
            let request = Request {
                method: "POST",
                path: AUTHORIZE_PATH,
                query: "",
                content_type: Some(FORM),
                cookie: None,
                body: b"",
            };
            assert_eq!(handle(&db, &config, request).await.status, 503);
        }
    }

    #[tokio::test]
    async fn unverified_redirects_are_never_followed() {
        let db = database().await;
        let id = client_id(&db).await;
        for (name, value) in [
            ("client_id", "unknown"),
            ("redirect_uri", "https://client.example/callback"),
            ("redirect_uri", "https://evil.example/"),
        ] {
            let mut query = authorize_query(&id, READ_SCOPE);
            query.iter_mut().find(|(key, _)| *key == name).unwrap().1 = value;
            let reply = get(&db, &config(), &query).await;
            assert_eq!(reply.status, 400);
            assert_eq!(header(&reply, "Location"), "");
        }
        let mut repeated = authorize_query(&id, READ_SCOPE);
        repeated.push(("redirect_uri", "https://evil.example/"));
        assert_eq!(get(&db, &config(), &repeated).await.status, 400);
    }

    #[tokio::test]
    async fn invalid_authorization_parameters_are_reported_to_the_client() {
        let db = database().await;
        let id = client_id(&db).await;
        for (name, value, error) in [
            ("response_type", "token", "unsupported_response_type"),
            ("code_challenge_method", "plain", "invalid_request"),
            ("code_challenge_method", "", "invalid_request"),
            ("code_challenge", "", "invalid_request"),
            ("scope", "admin", "invalid_scope"),
            ("resource", "https://other.example/mcp", "invalid_target"),
            ("resource", "https://dict.example/other", "invalid_target"),
        ] {
            let mut query = authorize_query(&id, READ_SCOPE);
            query.iter_mut().find(|(key, _)| *key == name).unwrap().1 = value;
            let reply = get(&db, &config(), &query).await;
            assert_eq!(redirect_param(&reply, "error").as_deref(), Some(error));
            assert_eq!(redirect_param(&reply, "state").as_deref(), Some("a b&c"));
        }
    }

    #[tokio::test]
    async fn consent_page_is_escaped_and_cannot_be_framed() {
        let db = database().await;
        let id = client_id(&db).await;
        let reply = get(&db, &config(), &authorize_query(&id, "")).await;
        assert_eq!(header(&reply, "X-Frame-Options"), "DENY");
        assert!(header(&reply, "Content-Security-Policy").contains("frame-ancestors 'none'"));
        let html = String::from_utf8(reply.body).unwrap();
        assert!(html.contains("&lt;b&gt;App&lt;/b&gt;") && !html.contains("<b>App"));
        // Read-only is the default when no scope is requested.
        assert!(html.contains(READ_SCOPE) && !html.contains(WRITE_SCOPE));
    }

    #[tokio::test]
    async fn consent_requires_csrf_token_and_credentials() {
        let db = database().await;
        let id = client_id(&db).await;
        let (cookie, token) = open_page(&db, &id, READ_SCOPE).await;
        let submit = async |cookie: Option<&str>, token: &str, password: &str, action: &str| {
            let fields = [
                ("request", token),
                ("username", "owner"),
                ("password", password),
                ("scope", READ_SCOPE),
                ("action", action),
            ];
            post(&db, AUTHORIZE_PATH, cookie, &fields).await
        };

        let other_cookie = format!("{COOKIE}={}", random_token("").unwrap());
        for (cookie, token) in [
            (None, token.as_str()),
            (Some(other_cookie.as_str()), token.as_str()),
            (Some(cookie.as_str()), ""),
            (Some(cookie.as_str()), "a.b.c"),
        ] {
            assert_eq!(
                submit(cookie, token, "password", "approve").await.status,
                400
            );
        }

        // A login JWT signed with AUTH_SECRET itself is not a consent token.
        let mut consent =
            open_consent(&config(), &token, cookie_value(Some(&cookie), COOKIE)).unwrap();
        let key = EncodingKey::from_secret(b"secret").unwrap();
        let forged = encode(&Header::default(), &consent, &key).unwrap();
        let reply = submit(Some(&cookie), &forged, "password", "approve").await;
        assert_eq!(reply.status, 400);
        consent.exp = now() - 3600;
        let expired = seal_consent(&config(), &consent).unwrap();
        let reply = submit(Some(&cookie), &expired, "password", "approve").await;
        assert_eq!(reply.status, 400);

        let reply = submit(Some(&cookie), &token, "wrong", "approve").await;
        assert_eq!(reply.status, 401);
        let reply = submit(Some(&cookie), &token, "", "deny").await;
        assert_eq!(
            redirect_param(&reply, "error").as_deref(),
            Some("access_denied")
        );
        let reply = submit(Some(&cookie), &token, "password", "approve").await;
        assert!(redirect_param(&reply, "code").is_some());
    }

    #[tokio::test]
    async fn owner_can_narrow_but_not_widen_scopes() {
        let db = database().await;
        let id = client_id(&db).await;

        let (cookie, token) = open_page(&db, &id, "dictionary:read dictionary:write").await;
        let mut fields = vec![
            ("request", token.as_str()),
            ("username", "owner"),
            ("password", "password"),
            ("action", "approve"),
        ];
        let reply = post(&db, AUTHORIZE_PATH, Some(&cookie), &fields).await;
        assert_eq!(reply.status, 400, "at least one scope is required");
        fields.push(("scope", READ_SCOPE));
        let reply = post(&db, AUTHORIZE_PATH, Some(&cookie), &fields).await;
        let code = redirect_param(&reply, "code").unwrap();
        let (access, _) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        assert_eq!(scopes_of(&db, &access).await.unwrap(), [READ_SCOPE]);

        let (cookie, token) = open_page(&db, &id, READ_SCOPE).await;
        fields[0].1 = &token;
        fields.push(("scope", WRITE_SCOPE));
        let reply = post(&db, AUTHORIZE_PATH, Some(&cookie), &fields).await;
        let code = redirect_param(&reply, "code").unwrap();
        let (access, _) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        assert_eq!(scopes_of(&db, &access).await.unwrap(), [READ_SCOPE]);
    }

    #[tokio::test]
    async fn access_tokens_are_bound_to_the_resource_and_expire() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE, WRITE_SCOPE]).await;
        let reply = exchange(&db, &id, &code, VERIFIER).await;
        assert_eq!(header(&reply, "Cache-Control"), "no-store");
        assert_eq!(header(&reply, "Pragma"), "no-cache");
        let (access, refresh_token) = tokens(&reply);
        assert_eq!(
            scopes_of(&db, &access).await.unwrap(),
            [READ_SCOPE, WRITE_SCOPE]
        );
        assert!(scopes_of(&db, &refresh_token).await.is_none());
        let other = authenticate_access_token(&db, &access, "https://other.example").await;
        assert!(other.unwrap().is_none());

        let found: Option<McpOauthAccessToken> = db
            .query_first(Queries::FindMcpOauthAccessToken {
                token_hash: &hash_token(&access),
                resource: &resource_uri(ISSUER),
                now: now() + ACCESS_TOKEN_TTL + 1,
            })
            .await
            .unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn codes_are_single_use_and_replay_revokes_the_grant() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE]).await;

        let other = client_id(&db).await;
        assert_eq!(exchange(&db, &other, &code, VERIFIER).await.status, 400);

        let (access, refresh_token) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        assert!(scopes_of(&db, &access).await.is_some());

        let replay = exchange(&db, &id, &code, VERIFIER).await;
        assert_eq!(body_json(&replay)["error"], "invalid_grant");
        assert!(scopes_of(&db, &access).await.is_none());
        let reply = refresh_with(&db, &id, &refresh_token, "").await;
        assert_eq!(body_json(&reply)["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn codes_require_matching_verifier_redirect_and_freshness() {
        let db = database().await;
        let id = client_id(&db).await;

        let code = approve(&db, &id, &[READ_SCOPE]).await;
        let wrong = VERIFIER.replace('d', "e");
        let reply = exchange(&db, &id, &code, &wrong).await;
        assert_eq!(body_json(&reply)["error"], "invalid_grant");
        // The failed attempt consumed the code.
        assert_eq!(exchange(&db, &id, &code, VERIFIER).await.status, 400);

        let code = approve(&db, &id, &[READ_SCOPE]).await;
        let fields = [
            ("grant_type", "authorization_code"),
            ("client_id", id.as_str()),
            ("code", &code),
            ("redirect_uri", "https://client.example/callback"),
            ("code_verifier", VERIFIER),
        ];
        let reply = post(&db, TOKEN_PATH, None, &fields).await;
        assert_eq!(body_json(&reply)["error"], "invalid_grant");

        let code = approve(&db, &id, &[READ_SCOPE]).await;
        db.execute(crate::d1::RawQuery {
            sql: "UPDATE mcp_oauth_codes SET expires_at = ?".to_string(),
            params: vec![(now() - 1).into()],
        })
        .await
        .unwrap();
        let reply = exchange(&db, &id, &code, VERIFIER).await;
        assert_eq!(body_json(&reply)["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn refresh_tokens_rotate_and_reuse_revokes_the_grant() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE, WRITE_SCOPE]).await;
        let (_, first) = tokens(&exchange(&db, &id, &code, VERIFIER).await);

        let other = client_id(&db).await;
        assert_eq!(refresh_with(&db, &other, &first, "").await.status, 400);

        // A narrowed access token does not narrow the next refresh token.
        let (narrow, second) = tokens(&refresh_with(&db, &id, &first, READ_SCOPE).await);
        assert_eq!(scopes_of(&db, &narrow).await.unwrap(), [READ_SCOPE]);
        let (full, third) = tokens(&refresh_with(&db, &id, &second, "").await);
        assert_eq!(scopes_of(&db, &full).await.unwrap().len(), 2);
        assert_ne!(second, third);

        assert_eq!(refresh_with(&db, &id, &first, "").await.status, 400);
        assert!(scopes_of(&db, &full).await.is_none());
        assert_eq!(refresh_with(&db, &id, &third, "").await.status, 400);
    }

    #[tokio::test]
    async fn refresh_cannot_exceed_the_granted_scopes() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE]).await;
        let (_, token) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        let reply = refresh_with(&db, &id, &token, WRITE_SCOPE).await;
        assert_eq!(body_json(&reply)["error"], "invalid_scope");
        // The rejected request must not have consumed the token.
        tokens(&refresh_with(&db, &id, &token, "").await);
    }

    #[tokio::test]
    async fn clients_can_revoke_their_own_tokens_only() {
        let db = database().await;
        let id = client_id(&db).await;
        let other = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE]).await;
        let (access, refresh_token) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        let revoke_as = async |client: &str, token: &str| {
            let fields = [("client_id", client), ("token", token)];
            assert_eq!(post(&db, REVOKE_PATH, None, &fields).await.status, 200);
        };

        revoke_as(&other, &access).await;
        revoke_as(&other, &refresh_token).await;
        revoke_as(&id, "unknown").await;
        assert!(scopes_of(&db, &access).await.is_some());

        revoke_as(&id, &access).await;
        assert!(scopes_of(&db, &access).await.is_none());
        let (access, refresh_token) = tokens(&refresh_with(&db, &id, &refresh_token, "").await);
        revoke_as(&id, &refresh_token).await;
        assert!(scopes_of(&db, &access).await.is_none());
        assert_eq!(refresh_with(&db, &id, &refresh_token, "").await.status, 400);
    }

    #[tokio::test]
    async fn owner_can_list_and_revoke_grants() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE]).await;
        assert!(
            list_grants(&db).await.unwrap().is_empty(),
            "not yet redeemed"
        );
        let (access, refresh_token) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        scopes_of(&db, &access).await.unwrap();

        let grants = list_grants(&db).await.unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].scopes, [READ_SCOPE]);
        assert!(grants[0].last_used_at.is_some());

        revoke_grant(&db, &grants[0].id).await.unwrap();
        assert!(list_grants(&db).await.unwrap().is_empty());
        assert!(scopes_of(&db, &access).await.is_none());
        assert_eq!(refresh_with(&db, &id, &refresh_token, "").await.status, 400);
    }

    #[tokio::test]
    async fn cleanup_keeps_live_grants() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE]).await;
        let (access, refresh_token) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        let age = async |sql: &str| {
            let query = crate::d1::RawQuery {
                sql: sql.to_string(),
                params: vec![],
            };
            db.execute(query).await.unwrap();
        };
        age("UPDATE mcp_oauth_grants SET created_at = 1").await;
        age("UPDATE mcp_oauth_clients SET created_at = 1, last_used_at = 1").await;
        age("UPDATE mcp_oauth_codes SET expires_at = 1").await;
        cleanup(&db).await.unwrap();
        assert!(scopes_of(&db, &access).await.is_some());
        age("UPDATE mcp_oauth_access_tokens SET expires_at = 1").await;
        cleanup(&db).await.unwrap();
        let (_, refresh_token) = tokens(&refresh_with(&db, &id, &refresh_token, "").await);

        age("UPDATE mcp_oauth_access_tokens SET expires_at = 1").await;
        age("UPDATE mcp_oauth_refresh_tokens SET expires_at = 1").await;
        age("UPDATE mcp_oauth_clients SET last_used_at = 1").await;
        cleanup(&db).await.unwrap();
        let reply = refresh_with(&db, &id, &refresh_token, "").await;
        assert_eq!(body_json(&reply)["error"], "invalid_client");
    }

    #[tokio::test]
    async fn plaintext_secrets_are_not_stored() {
        let db = database().await;
        let id = client_id(&db).await;
        let code = approve(&db, &id, &[READ_SCOPE]).await;
        let (access, refresh_token) = tokens(&exchange(&db, &id, &code, VERIFIER).await);
        for (table, secret) in [
            ("mcp_oauth_codes", &code),
            ("mcp_oauth_access_tokens", &access),
            ("mcp_oauth_refresh_tokens", &refresh_token),
        ] {
            let rows: Vec<Value> = db
                .query_all(crate::d1::RawQuery {
                    sql: format!("SELECT * FROM {table}"),
                    params: vec![],
                })
                .await
                .unwrap();
            assert!(!rows.is_empty());
            assert!(!serde_json::to_string(&rows).unwrap().contains(secret));
        }
    }
}
