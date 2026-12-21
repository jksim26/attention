//! The OAuth door: OAuth 2.1 with PKCE (S256), dynamic client registration
//! and a one-time login code, so an agent that can only sign in with OAuth
//! (a ChatGPT custom connector, for one) can call the tools directly.
//!
//! Attention is its own authorization server for one owner. The login page
//! asks for a code from `attention pair`, which only someone at the machine
//! can make. A registered client's id encodes its redirects, so nothing about
//! clients is stored and registering cannot crowd anyone out. Only SHA-256
//! hashes of the login code, authorization codes and tokens are kept, in
//! `<root>/oauth.json`, written under `<root>/oauth.lock`.

use std::fs;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::ledger::Lock;

pub const RESOURCE_PATH: &str = "/oauth/mcp";
pub const RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
pub const SERVER_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
pub const AUTHORIZE_PATH: &str = "/oauth/authorize";
pub const TOKEN_PATH: &str = "/oauth/token";
pub const REGISTER_PATH: &str = "/oauth/register";
pub const SCOPE: &str = "attention";

const LOGIN_SECS: i64 = 60 * 60;
const CODE_SECS: i64 = 5 * 60;
const ACCESS_SECS: i64 = 60 * 60;
const REFRESH_SECS: i64 = 60 * 24 * 60 * 60;
const MAX_GRANTS: usize = 8;
/// Letters and digits that are hard to confuse when read aloud or retyped.
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A plain HTTPS URL: no credentials, query or fragment.
fn https(value: &str) -> Option<url::Url> {
    let parsed = url::Url::parse(value).ok()?;
    (parsed.scheme() == "https"
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none())
    .then_some(parsed)
}

/// The door's public address and the callbacks it accepts.
pub struct Door {
    resource: url::Url,
    issuer: String,
    redirect_prefixes: Vec<String>,
}

impl Door {
    /// `resource` is the public HTTPS address of `/oauth/mcp` on `serve`.
    pub fn new(resource: &str, redirect_prefixes: &[String]) -> Result<Door, String> {
        let parsed = https(resource)
            .ok_or("oauth.resource must be a plain https:// URL ending in /oauth/mcp")?;
        if parsed.path() != RESOURCE_PATH {
            return Err("oauth.resource must end in /oauth/mcp".into());
        }
        if redirect_prefixes.is_empty() || redirect_prefixes.iter().any(|p| https(p).is_none()) {
            return Err("oauth.redirect_prefixes must be plain https:// URLs".into());
        }
        Ok(Door {
            issuer: parsed.origin().ascii_serialization(),
            resource: parsed,
            redirect_prefixes: redirect_prefixes.to_vec(),
        })
    }

    pub fn resource(&self) -> &str {
        self.resource.as_str()
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn resource_metadata(&self) -> Value {
        json!({
            "resource": self.resource(),
            "authorization_servers": [self.issuer],
            "scopes_supported": [SCOPE],
            "bearer_methods_supported": ["header"],
        })
    }

    pub fn server_metadata(&self) -> Value {
        let at = |path: &str| format!("{}{path}", self.issuer);
        json!({
            "issuer": self.issuer,
            "authorization_endpoint": at(AUTHORIZE_PATH),
            "token_endpoint": at(TOKEN_PATH),
            "registration_endpoint": at(REGISTER_PATH),
            "scopes_supported": [SCOPE],
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "authorization_response_iss_parameter_supported": true,
        })
    }

    /// The `WWW-Authenticate` value of a 401 that starts the sign-in.
    pub fn challenge(&self, invalid: bool) -> String {
        let mut c = format!(
            "Bearer resource_metadata=\"{}{RESOURCE_METADATA_PATH}\", scope=\"{SCOPE}\"",
            self.issuer
        );
        if invalid {
            c.push_str(", error=\"invalid_token\"");
        }
        c
    }

    /// A browser may call `/oauth/mcp` only from the door's own origin or a
    /// callback's origin. No `Origin` header (a server) is fine; the access
    /// token is required either way.
    pub fn origin_allowed(&self, origins: &[&str]) -> bool {
        match origins {
            [] => true,
            [o] => {
                *o == self.issuer
                    || self
                        .redirect_prefixes
                        .iter()
                        .any(|p| https(p).is_some_and(|u| u.origin().ascii_serialization() == *o))
            }
            _ => false,
        }
    }

    /// A callback the door may send a browser back to: equal to a prefix, or
    /// a prefix ending in `/` plus one plain path segment.
    pub fn allowed_redirect(&self, uri: &str) -> bool {
        let Some(parsed) = https(uri) else {
            return false;
        };
        if parsed.as_str() != uri {
            return false;
        }
        self.redirect_prefixes.iter().any(|p| {
            (!p.ends_with('/') && uri == p)
                || (p.ends_with('/')
                    && uri.strip_prefix(p.as_str()).is_some_and(|rest| {
                        !rest.is_empty()
                            && rest
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
                    }))
        })
    }

    fn registered_redirects(&self, client_id: &str) -> Option<Vec<String>> {
        let bytes = URL_SAFE_NO_PAD
            .decode(client_id.strip_prefix("atc_")?)
            .ok()?;
        let redirects: Vec<String> = String::from_utf8(bytes)
            .ok()?
            .split(' ')
            .map(str::to_string)
            .collect();
        redirects
            .iter()
            .all(|u| self.allowed_redirect(u))
            .then_some(redirects)
    }

    /// Dynamic client registration (RFC 7591), for allowed callbacks only.
    pub fn register(&self, body: &[u8]) -> Result<Value, Value> {
        let asked: Value = serde_json::from_slice(body)
            .map_err(|_| oauth_error("invalid_client_metadata", "the body is not JSON"))?;
        let redirects: Vec<String> = asked["redirect_uris"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|u| u.as_str().unwrap_or("").to_string())
            .collect();
        if redirects.is_empty() || !redirects.iter().all(|u| self.allowed_redirect(u)) {
            return Err(oauth_error(
                "invalid_redirect_uri",
                "only the configured callbacks may register here",
            ));
        }
        match asked["token_endpoint_auth_method"].as_str() {
            None | Some("none") => {}
            Some(_) => {
                return Err(oauth_error(
                    "invalid_client_metadata",
                    "token_endpoint_auth_method must be none",
                ))
            }
        }
        Ok(json!({
            "client_id": format!("atc_{}", URL_SAFE_NO_PAD.encode(redirects.join(" "))),
            "client_id_issued_at": unix_now(),
            "redirect_uris": redirects,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "scope": SCOPE,
        }))
    }

    /// Check an authorization request.
    pub fn check(&self, params: &[(String, String)]) -> Result<Request, Refusal> {
        let here = |m: &str| Err(Refusal::Here(m.to_string()));
        let Some(client_id) = param(params, "client_id").filter(|c| !c.is_empty()) else {
            return here("the request names no client");
        };
        let Some(redirect_uri) = param(params, "redirect_uri") else {
            return here("the request names no redirect");
        };
        match self.registered_redirects(client_id) {
            Some(allowed) if allowed.iter().any(|a| a == redirect_uri) => {}
            Some(_) => return here("this redirect is not registered for the client"),
            None => return here("unknown client"),
        }
        let request = Request {
            client_id: client_id.to_string(),
            redirect_uri: redirect_uri.to_string(),
            challenge: param(params, "code_challenge").unwrap_or("").to_string(),
            state: param(params, "state").map(str::to_string),
        };
        let there = |m: &str| Err(Refusal::There(m.to_string(), Box::new(request.clone())));
        if param(params, "response_type") != Some("code") {
            return there("unsupported_response_type");
        }
        let challenge_ok = (43..=128).contains(&request.challenge.len())
            && request
                .challenge
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if param(params, "code_challenge_method") != Some("S256") || !challenge_ok {
            return there("invalid_request");
        }
        if param(params, "resource").is_some_and(|r| r != self.resource()) {
            return there("invalid_target");
        }
        if param(params, "scope").is_some_and(|s| !s.split_ascii_whitespace().all(|s| s == SCOPE)) {
            return there("invalid_scope");
        }
        Ok(request)
    }

    /// Where to send the browser back to, with `iss` always set (RFC 9207).
    pub fn back(&self, request: &Request, fields: &[(&str, &str)]) -> String {
        let mut url = url::Url::parse(&request.redirect_uri).expect("checked redirect");
        {
            let mut query = url.query_pairs_mut();
            for (k, v) in fields {
                query.append_pair(k, v);
            }
            if let Some(state) = &request.state {
                query.append_pair("state", state);
            }
            query.append_pair("iss", self.issuer());
        }
        url.into()
    }

    /// The token endpoint: an authorization code or a refresh token for tokens.
    pub fn token(&self, root: &Path, form: &[(String, String)]) -> Result<Value, Value> {
        let get = |name| param(form, name).unwrap_or("");
        let grant = |m: &str| oauth_error("invalid_grant", m);
        if param(form, "resource").is_some_and(|r| r != self.resource()) {
            return Err(oauth_error("invalid_target", "unknown resource"));
        }
        let client = get("client_id");
        let saved = |r: Result<Result<Value, Value>, String>| {
            r.map_err(|_| oauth_error("server_error", "cannot save the grant"))?
        };
        match get("grant_type") {
            "authorization_code" => {
                let hash = sha256_hex(get("code").as_bytes());
                let verifier = get("code_verifier");
                let redirect = get("redirect_uri");
                saved(with_state(root, |state| {
                    let codes = state["codes"].as_array_mut().expect("a list");
                    // Spent whatever happens next: a code is good once.
                    let at = codes
                        .iter()
                        .position(|c| same(c["hash"].as_str().unwrap_or(""), &hash))
                        .ok_or_else(|| grant("the code is wrong, used or expired"))?;
                    let code = codes.remove(at);
                    if code["client"].as_str() != Some(client)
                        || code["redirect_uri"].as_str() != Some(redirect)
                    {
                        return Err(grant("the code was issued to another client or redirect"));
                    }
                    if !pkce_matches(verifier, code["challenge"].as_str().unwrap_or("")) {
                        return Err(grant("the code verifier does not match"));
                    }
                    let (stored, reply) = new_grant(client);
                    state["grants"].as_array_mut().expect("a list").push(stored);
                    cap(&mut state["grants"], MAX_GRANTS, "created");
                    Ok(reply)
                }))
            }
            "refresh_token" => {
                let hash = sha256_hex(get("refresh_token").as_bytes());
                saved(with_state(root, |state| {
                    let grants = state["grants"].as_array_mut().expect("a list");
                    let at = grants
                        .iter()
                        .position(|g| same(g["refresh"].as_str().unwrap_or(""), &hash))
                        .ok_or_else(|| grant("the refresh token is wrong, used or expired"))?;
                    if !client.is_empty() && grants[at]["client"].as_str() != Some(client) {
                        return Err(grant("the refresh token belongs to another client"));
                    }
                    // The old pair stops working the moment the new one exists.
                    let owner = grants[at]["client"].as_str().unwrap_or("").to_string();
                    let (stored, reply) = new_grant(&owner);
                    grants[at] = stored;
                    Ok(reply)
                }))
            }
            _ => Err(oauth_error(
                "unsupported_grant_type",
                "use authorization_code or refresh_token",
            )),
        }
    }
}

/// A checked authorization request.
#[derive(Debug, Clone)]
pub struct Request {
    pub client_id: String,
    pub redirect_uri: String,
    pub challenge: String,
    pub state: Option<String>,
}

/// Why an authorization request was refused.
#[derive(Debug)]
pub enum Refusal {
    /// The client or its redirect cannot be trusted: say so on the page.
    Here(String),
    /// Tell the client, at its own redirect.
    There(String, Box<Request>),
}

/// RFC 6749 error body.
fn oauth_error(code: &str, description: &str) -> Value {
    json!({ "error": code, "error_description": description })
}

fn param<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut found = params.iter().filter(|(k, _)| k == name);
    let first = found.next().map(|(_, v)| v.as_str());
    // A repeated parameter is refused, as RFC 6749 asks.
    if found.next().is_some() {
        return Some("\u{0}");
    }
    first
}

/// The token from an `Authorization: Bearer <token>` value, if well formed.
pub fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("Bearer")
        && !token.is_empty()
        && token.len() <= 512
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)))
    .then_some(token)
}

/// Every tool needs the one scope.
pub fn annotate_tools(reply: &mut Value) {
    if let Some(tools) = reply["result"]["tools"].as_array_mut() {
        for tool in tools {
            tool["_meta"]["securitySchemes"] = json!([{"type": "oauth2", "scopes": [SCOPE]}]);
        }
    }
}

// ---------------------------------------------------------------- state --

fn state_path(root: &Path) -> PathBuf {
    root.join("oauth.json")
}

fn load(root: &Path) -> Value {
    let mut state = fs::read_to_string(state_path(root))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    for key in ["codes", "grants"] {
        if !state[key].is_array() {
            state[key] = json!([]);
        }
    }
    state
}

fn save(root: &Path, state: &Value) -> Result<(), String> {
    let path = state_path(root);
    let tmp = root.join("oauth.json.tmp");
    let io = |e: std::io::Error| format!("{}: {e}", path.display());
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&tmp).map_err(io)?;
    std::io::Write::write_all(&mut out, state.to_string().as_bytes()).map_err(io)?;
    drop(out);
    fs::rename(&tmp, &path).map_err(io)
}

/// Read, change and write the state under the lock file. Expired codes and
/// grants are dropped on the way.
fn with_state<T>(root: &Path, change: impl FnOnce(&mut Value) -> T) -> Result<T, String> {
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let _lock = Lock::take(root.join("oauth.lock"))?;
    let mut state = load(root);
    let now = unix_now();
    retain(&mut state["codes"], |v| {
        v["expires"].as_i64().is_some_and(|t| t > now)
    });
    retain(&mut state["grants"], |v| {
        v["refresh_expires"].as_i64().is_some_and(|t| t > now)
    });
    if state["login"]["expires"].as_i64().is_none_or(|t| t <= now) {
        state.as_object_mut().expect("an object").remove("login");
    }
    let out = change(&mut state);
    save(root, &state)?;
    Ok(out)
}

fn retain(list: &mut Value, keep: impl FnMut(&Value) -> bool) {
    if let Some(items) = list.as_array_mut() {
        items.retain(keep);
    }
}

/// Keep the newest `max` of a list, by the given time field.
fn cap(list: &mut Value, max: usize, by: &str) {
    if let Some(items) = list.as_array_mut() {
        items.sort_by_key(|v| std::cmp::Reverse(v[by].as_i64().unwrap_or(0)));
        items.truncate(max);
    }
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("a random source");
    bytes
}

fn random(prefix: &str) -> String {
    let hex: String = random_bytes::<32>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{prefix}{hex}")
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The code as typed, without dashes, spaces and case.
fn normal(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `attention pair`: a one-time login code for the sign-in page, replacing
/// any that was waiting. Only its hash is kept.
pub fn create_login(root: &Path) -> Result<String, String> {
    // 15 characters of a 32-letter alphabet: 75 bits, far beyond guessing.
    let letters: String = random_bytes::<15>()
        .iter()
        .map(|b| ALPHABET[(b % 32) as usize] as char)
        .collect();
    let code = format!(
        "AT-{}-{}-{}",
        &letters[..5],
        &letters[5..10],
        &letters[10..]
    );
    let hash = sha256_hex(normal(&code).as_bytes());
    with_state(root, |state| {
        state["login"] = json!({ "hash": hash, "expires": unix_now() + LOGIN_SECS });
    })?;
    Ok(code)
}

/// Spend the login code if `code` is it. A wrong code changes nothing: the
/// code is far too long to guess, and cancelling it on a wrong guess would
/// let a stranger cancel a sign-in in progress.
pub fn consume_login(root: &Path, code: &str) -> bool {
    let given = sha256_hex(normal(code).as_bytes());
    with_state(root, |state| {
        let ok = same(state["login"]["hash"].as_str().unwrap_or(""), &given);
        if ok {
            state.as_object_mut().expect("an object").remove("login");
        }
        ok
    })
    .unwrap_or(false)
}

/// The owner gave the right login code: make an authorization code.
pub fn grant_code(root: &Path, request: &Request) -> Result<String, String> {
    let code = random("atk_");
    let hash = sha256_hex(code.as_bytes());
    with_state(root, |state| {
        state["codes"].as_array_mut().expect("a list").push(json!({
            "hash": hash,
            "client": request.client_id,
            "redirect_uri": request.redirect_uri,
            "challenge": request.challenge,
            "expires": unix_now() + CODE_SECS,
        }));
        cap(&mut state["codes"], MAX_GRANTS, "expires");
    })?;
    Ok(code)
}

fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        && same(
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            challenge,
        )
}

fn new_grant(client: &str) -> (Value, Value) {
    let access = random("ato_");
    let refresh = random("atr_");
    let now = unix_now();
    let stored = json!({
        "client": client,
        "access": sha256_hex(access.as_bytes()),
        "access_expires": now + ACCESS_SECS,
        "refresh": sha256_hex(refresh.as_bytes()),
        "refresh_expires": now + REFRESH_SECS,
        "created": now,
    });
    let reply = json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": ACCESS_SECS,
        "refresh_token": refresh,
        "scope": SCOPE,
    });
    (stored, reply)
}

/// Whether `access` is a live access token.
pub fn authenticate(root: &Path, access: &str) -> bool {
    let hash = sha256_hex(access.as_bytes());
    let now = unix_now();
    load(root)["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|g| {
            same(g["access"].as_str().unwrap_or(""), &hash)
                && g["access_expires"].as_i64().is_some_and(|t| t > now)
        })
}

/// `attention oauth status`.
pub fn status(root: &Path) -> String {
    let state = load(root);
    let now = unix_now();
    let count = |key: &str, field: &str| {
        state[key].as_array().map_or(0, |l| {
            l.iter()
                .filter(|v| v[field].as_i64().is_some_and(|t| t > now))
                .count()
        })
    };
    let login = state["login"]["expires"].as_i64().is_some_and(|t| t > now);
    format!(
        "OAuth: {} signed-in grant(s), {} authorization code(s) waiting, login code {}",
        count("grants", "refresh_expires"),
        count("codes", "expires"),
        if login { "waiting" } else { "none" }
    )
}

/// `attention oauth revoke`: every grant, code and login code ends now.
pub fn revoke(root: &Path) -> Result<(), String> {
    with_state(root, |state| {
        *state = json!({ "codes": [], "grants": [] });
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The login page: the request travels in hidden fields, the owner adds the
/// one-time code.
pub fn login_page(params: &[(String, String)], problem: Option<&str>) -> String {
    let hidden: String = params
        .iter()
        .filter(|(k, _)| k != "login_code")
        .map(|(k, v)| {
            format!(
                "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                escape(k),
                escape(v)
            )
        })
        .collect();
    let problem = problem
        .map(|p| format!("<p class=\"problem\">{}</p>", escape(p)))
        .unwrap_or_default();
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>Connect to Attention</title><style>\
body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:3rem auto;padding:0 1rem;color:#222}}\
input[type=text]{{font:inherit;width:100%;padding:.5rem;box-sizing:border-box;letter-spacing:.05em}}\
button{{font:inherit;margin-top:1rem;padding:.5rem 1.25rem}}code{{background:#f2f2f2;padding:0 .25rem}}\
.problem{{color:#a00}}</style></head><body>\
<h1>Connect to Attention</h1>\
<p>An app asks to read and change your open-loops ledger.</p>\
<p><strong>Only continue if you just pressed Connect yourself.</strong> \
If someone sent you this link, close it.</p>\
<p>On the computer that runs Attention, run <code>attention pair</code> \
and paste the code it prints. A code works once.</p>{problem}\
<form method=\"post\" action=\"{AUTHORIZE_PATH}\">{hidden}\
<label for=\"login_code\">Login code</label>\
<input type=\"text\" id=\"login_code\" name=\"login_code\" autocomplete=\"off\" \
autocapitalize=\"characters\" spellcheck=\"false\" required placeholder=\"AT-XXXXX-XXXXX-XXXXX\">\
<button type=\"submit\">Connect</button></form></body></html>"
    )
}

/// A page that only explains, for a request that cannot be trusted.
pub fn refusal_page(why: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>Attention sign-in refused</title></head><body style=\"font:16px system-ui;\
max-width:32rem;margin:3rem auto\"><h1>Sign-in refused</h1><p>{}</p></body></html>",
        escape(why)
    )
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ledger::tests::temp_root;

    pub const RESOURCE: &str = "https://pc.example.net:8443/oauth/mcp";
    pub const REDIRECT: &str = "https://chatgpt.com/connector_platform_oauth_redirect";
    pub const VERIFIER: &str = "a-verifier-of-enough-length-0123456789-abcdefghij";

    pub fn door() -> Door {
        Door::new(RESOURCE, &Config::default().oauth_redirect_prefixes).unwrap()
    }

    pub fn challenge() -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))
    }

    pub fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    pub fn client() -> String {
        door()
            .register(json!({"redirect_uris": [REDIRECT]}).to_string().as_bytes())
            .unwrap()["client_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    pub fn authorize_params(client: &str) -> Vec<(String, String)> {
        pairs(&[
            ("response_type", "code"),
            ("client_id", client),
            ("redirect_uri", REDIRECT),
            ("code_challenge", &challenge()),
            ("code_challenge_method", "S256"),
            ("state", "xyz"),
            ("scope", SCOPE),
            ("resource", RESOURCE),
        ])
    }

    fn code_form(code: &str, client: &str) -> Vec<(String, String)> {
        pairs(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", VERIFIER),
            ("redirect_uri", REDIRECT),
            ("client_id", client),
            ("resource", RESOURCE),
        ])
    }

    #[test]
    fn metadata_names_one_issuer() {
        let d = door();
        assert_eq!(d.issuer(), "https://pc.example.net:8443");
        assert_eq!(
            d.resource_metadata()["authorization_servers"],
            json!([d.issuer()])
        );
        let server = d.server_metadata();
        assert_eq!(server["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(
            server["token_endpoint"],
            "https://pc.example.net:8443/oauth/token"
        );
        assert_eq!(
            server["registration_endpoint"],
            "https://pc.example.net:8443/oauth/register"
        );
        for bad in [
            "http://pc/oauth/mcp",
            "https://pc/mcp",
            "https://u:p@pc/oauth/mcp",
            "https://pc/oauth/mcp?x=1",
        ] {
            assert!(
                Door::new(bad, &Config::default().oauth_redirect_prefixes).is_err(),
                "{bad}"
            );
        }
        assert!(Door::new(RESOURCE, &[]).is_err());
        assert!(Door::new(RESOURCE, &["http://x/cb".into()]).is_err());
        assert!(d.challenge(true).contains("invalid_token"));
    }

    #[test]
    fn only_configured_callbacks_register() {
        let d = door();
        assert!(d.allowed_redirect(REDIRECT));
        assert!(d.allowed_redirect("https://chatgpt.com/connector/oauth/abc123"));
        for bad in [
            "https://chatgpt.com.evil.test/connector_platform_oauth_redirect",
            "https://evil.test/connector_platform_oauth_redirect",
            "http://chatgpt.com/connector_platform_oauth_redirect",
            "https://chatgpt.com:8443/connector_platform_oauth_redirect",
            "https://chatgpt.com/connector_platform_oauth_redirect?x=1",
            "https://chatgpt.com/connector/oauth/",
            "https://chatgpt.com/connector/oauth/a/b",
            "https://chatgpt.com/elsewhere",
        ] {
            assert!(!d.allowed_redirect(bad), "{bad}");
        }
        assert!(d
            .register(b"{\"redirect_uris\":[\"https://evil.test/cb\"]}")
            .is_err());
        assert!(d.register(b"not json").is_err());
        let secret = json!({"redirect_uris": [REDIRECT], "token_endpoint_auth_method": "client_secret_basic"});
        assert!(d.register(secret.to_string().as_bytes()).is_err());
        // Registering stores nothing, so it can repeat without limit.
        assert_eq!(client(), client());
        // Another deployment can allow its own callbacks.
        let other = Door::new(RESOURCE, &["https://app.example/cb/".into()]).unwrap();
        assert!(other.allowed_redirect("https://app.example/cb/x1"));
        assert!(!other.allowed_redirect(REDIRECT));
        assert!(other.origin_allowed(&["https://app.example"]));
        assert!(!other.origin_allowed(&["https://chatgpt.com"]));
        assert!(d.origin_allowed(&[]) && d.origin_allowed(&["https://chatgpt.com"]));
        assert!(d.origin_allowed(&["https://pc.example.net:8443"]));
        assert!(!d.origin_allowed(&["https://evil.test"]));
        assert!(!d.origin_allowed(&["https://chatgpt.com", "https://chatgpt.com"]));
    }

    #[test]
    fn bad_clients_are_refused_on_the_page_and_bad_requests_at_the_redirect() {
        let d = door();
        assert!(matches!(
            d.check(&authorize_params("unknown")),
            Err(Refusal::Here(_))
        ));
        let forged = format!("atc_{}", URL_SAFE_NO_PAD.encode("https://evil.test/cb"));
        assert!(matches!(
            d.check(&authorize_params(&forged)),
            Err(Refusal::Here(_))
        ));
        let c = client();
        let mut p = authorize_params(&c);
        p[2].1 = "https://chatgpt.com/connector/oauth/other".into();
        assert!(matches!(d.check(&p), Err(Refusal::Here(_))));
        for (i, value, error) in [
            (0, "token", "unsupported_response_type"),
            (4, "plain", "invalid_request"),
            (3, "short", "invalid_request"),
            (7, "https://else.test/oauth/mcp", "invalid_target"),
            (6, "openid", "invalid_scope"),
        ] {
            let mut p = authorize_params(&c);
            p[i].1 = value.into();
            match d.check(&p) {
                Err(Refusal::There(e, r)) => {
                    assert_eq!(e, error);
                    let url = d.back(&r, &[("error", &e)]);
                    assert!(url.starts_with(REDIRECT));
                    assert!(url.contains("state=xyz"));
                    assert!(url.contains("iss=https%3A%2F%2Fpc.example.net%3A8443"));
                }
                other => panic!("{value}: {other:?}"),
            }
        }
        let mut twice = authorize_params(&c);
        twice.push(("client_id".into(), c.clone()));
        assert!(d.check(&twice).is_err());
    }

    #[test]
    fn login_code_works_once_and_a_wrong_guess_cancels_nothing() {
        let root = temp_root("oauth-login");
        assert!(!consume_login(&root, "AT-AAAAA-AAAAA-AAAAA"));
        let code = create_login(&root).unwrap();
        assert!(code.starts_with("AT-") && code.len() == 20);
        assert!(status(&root).contains("login code waiting"));
        assert!(!consume_login(&root, "AT-AAAAA-AAAAA-AAAAA"));
        assert!(
            consume_login(&root, &code.to_lowercase()),
            "case and dashes do not matter"
        );
        assert!(!consume_login(&root, &code), "spent");
        let saved = fs::read_to_string(root.join("oauth.json")).unwrap();
        assert!(!saved.contains(&code[3..8]));
    }

    #[test]
    fn a_code_and_a_refresh_token_each_work_once() {
        let root = temp_root("oauth-token");
        let d = door();
        let c = client();
        let request = d.check(&authorize_params(&c)).unwrap();
        let code = grant_code(&root, &request).unwrap();
        let tokens = d.token(&root, &code_form(&code, &c)).unwrap();
        let access = tokens["access_token"].as_str().unwrap();
        assert!(access.starts_with("ato_"));
        assert!(authenticate(&root, access));
        assert!(!authenticate(&root, "ato_wrong"));
        assert_eq!(
            d.token(&root, &code_form(&code, &c)).unwrap_err()["error"],
            "invalid_grant"
        );
        let saved = fs::read_to_string(root.join("oauth.json")).unwrap();
        assert!(!saved.contains(access), "only hashes are stored");

        let refresh = tokens["refresh_token"].as_str().unwrap();
        let form = pairs(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", &c),
        ]);
        let renewed = d.token(&root, &form).unwrap();
        assert!(!authenticate(&root, access), "the old pair dies");
        let new_access = renewed["access_token"].as_str().unwrap();
        assert!(authenticate(&root, new_access));
        assert_eq!(d.token(&root, &form).unwrap_err()["error"], "invalid_grant");
        assert_eq!(
            d.token(&root, &pairs(&[("grant_type", "password")]))
                .unwrap_err()["error"],
            "unsupported_grant_type"
        );
        revoke(&root).unwrap();
        assert!(!authenticate(&root, new_access));
        assert!(status(&root).starts_with("OAuth: 0 signed-in"));
    }

    #[test]
    fn a_code_needs_its_verifier_client_and_redirect_and_is_spent_on_any_try() {
        let root = temp_root("oauth-pkce");
        let d = door();
        let c = client();
        let request = d.check(&authorize_params(&c)).unwrap();
        for (field, value) in [
            (
                "code_verifier",
                "b-wrong-verifier-of-enough-length-0123456789-abcd",
            ),
            ("client_id", "atc_other"),
            ("redirect_uri", "https://chatgpt.com/connector/oauth/x"),
        ] {
            let code = grant_code(&root, &request).unwrap();
            let mut form = code_form(&code, &c);
            form.iter_mut().find(|(k, _)| k == field).unwrap().1 = value.into();
            assert_eq!(d.token(&root, &form).unwrap_err()["error"], "invalid_grant");
            assert!(d.token(&root, &code_form(&code, &c)).is_err(), "spent");
        }
    }

    #[test]
    fn bearer_parsing_and_page_escaping() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer abc"), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearer a b"), None);
        let page = login_page(&pairs(&[("state", "\"><script>x</script>")]), Some("<b>"));
        assert!(!page.contains("<script>x"));
        assert!(page.contains("&lt;b&gt;") && page.contains("attention pair"));
        let mut reply = json!({"result": {"tools": [{"name": "a"}]}});
        annotate_tools(&mut reply);
        assert_eq!(
            reply["result"]["tools"][0]["_meta"]["securitySchemes"][0]["scopes"][0],
            SCOPE
        );
    }
}
