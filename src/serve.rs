//! `attention serve`: MCP over HTTP at `/mcp` (bearer token), the OAuth door
//! when configured, and a tick every 60 s. Routing is a plain function of the
//! request so it can be tested without a socket.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;

use crate::config::Config;
use crate::ledger::Store;
use crate::oauth::{self, Door};
use crate::tools;

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: String,
}

fn reply(status: u16, content_type: &str, body: String) -> Reply {
    Reply {
        status,
        headers: vec![
            ("Content-Type", content_type.to_string()),
            ("Cache-Control", "no-store".to_string()),
        ],
        body,
    }
}

fn json_reply(status: u16, body: &Value) -> Reply {
    reply(status, "application/json", body.to_string())
}

fn html(status: u16, page: String) -> Reply {
    let mut r = reply(status, "text/html; charset=utf-8", page);
    r.headers.extend([
        ("Referrer-Policy", "no-referrer".to_string()),
        ("X-Frame-Options", "DENY".to_string()),
        (
            "Content-Security-Policy",
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https:; frame-ancestors 'none'"
                .to_string(),
        ),
    ]);
    r
}

fn redirect(to: String) -> Reply {
    let mut r = reply(302, "text/plain", String::new());
    r.headers.push(("Location", to));
    r
}

fn form(bytes: &[u8]) -> Vec<(String, String)> {
    url::form_urlencoded::parse(bytes).into_owned().collect()
}

/// What `route` needs from the running server.
pub struct App {
    pub store: Store,
    pub token: String,
    pub door: Option<Door>,
}

/// One HTTP request in, one reply out. `headers` are (lower-case name, value).
pub fn route(
    app: &App,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Reply {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let header = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    match (method, path) {
        ("GET", "/health") => return json_reply(200, &Value::from("ok")),
        ("POST", "/mcp") => {
            let want = format!("Bearer {}", app.token);
            if header("authorization") != [want.as_str()] {
                return json_reply(401, &serde_json::json!({}));
            }
            return mcp(app, body, false);
        }
        _ => {}
    }
    let Some(door) = &app.door else {
        return json_reply(404, &serde_json::json!({}));
    };
    let root = app.store.root();
    let authorize = |params: &[(String, String)]| {
        door.check(params).map_err(|refused| match refused {
            oauth::Refusal::There(error, request) => {
                redirect(door.back(&request, &[("error", &error)]))
            }
            oauth::Refusal::Here(why) => html(400, oauth::refusal_page(&why)),
        })
    };
    match (method, path) {
        ("GET", oauth::RESOURCE_METADATA_PATH) => json_reply(200, &door.resource_metadata()),
        ("GET", p) if p == format!("{}{}", oauth::RESOURCE_METADATA_PATH, oauth::RESOURCE_PATH) => {
            json_reply(200, &door.resource_metadata())
        }
        ("GET", oauth::SERVER_METADATA_PATH) => json_reply(200, &door.server_metadata()),
        ("POST", oauth::REGISTER_PATH) => match door.register(body) {
            Ok(client) => json_reply(201, &client),
            Err(e) => json_reply(400, &e),
        },
        ("GET", oauth::AUTHORIZE_PATH) => {
            let params = form(query.as_bytes());
            match authorize(&params) {
                Ok(_) => html(200, oauth::login_page(&params, None)),
                Err(r) => r,
            }
        }
        ("POST", oauth::AUTHORIZE_PATH) => {
            let params = form(body);
            let request = match authorize(&params) {
                Ok(r) => r,
                Err(r) => return r,
            };
            let code = params
                .iter()
                .find(|(k, _)| k == "login_code")
                .map_or("", |(_, v)| v.as_str());
            if !oauth::consume_login(root, code) {
                let problem =
                    "That code is wrong, used or expired. Make a new one with `attention pair`.";
                return html(200, oauth::login_page(&params, Some(problem)));
            }
            match oauth::grant_code(root, &request) {
                Ok(code) => {
                    eprintln!("attention: an OAuth client signed in");
                    redirect(door.back(&request, &[("code", &code)]))
                }
                Err(_) => html(
                    500,
                    oauth::refusal_page("could not save the sign-in; try again"),
                ),
            }
        }
        ("POST", oauth::TOKEN_PATH) => match door.token(root, &form(body)) {
            Ok(tokens) => json_reply(200, &tokens),
            Err(e) => json_reply(400, &e),
        },
        (_, oauth::RESOURCE_PATH) => {
            if !door.origin_allowed(&header("origin")) {
                return reply(403, "text/plain", "origin not allowed".into());
            }
            let auth = header("authorization");
            let token = match auth.as_slice() {
                [one] => oauth::bearer(one),
                _ => None,
            };
            if !token.is_some_and(|t| oauth::authenticate(root, t)) {
                let mut r = reply(401, "text/plain", "OAuth access token required".into());
                r.headers
                    .push(("WWW-Authenticate", door.challenge(!auth.is_empty())));
                return r;
            }
            if method != "POST" {
                return reply(405, "text/plain", String::new());
            }
            mcp(app, body, true)
        }
        _ => json_reply(404, &serde_json::json!({})),
    }
}

fn mcp(app: &App, body: &[u8], oauth: bool) -> Reply {
    let Ok(msg) = serde_json::from_slice::<Value>(body) else {
        return json_reply(
            400,
            &serde_json::json!({ "jsonrpc": "2.0", "id": null,
                "error": { "code": -32700, "message": "parse error" } }),
        );
    };
    let config = Config::load(app.store.root()).unwrap_or_default();
    match tools::handle(&app.store, &config, &msg, Utc::now()) {
        Some(mut r) => {
            if oauth && msg["method"] == "tools/list" {
                oauth::annotate_tools(&mut r);
            }
            json_reply(200, &r)
        }
        None => reply(202, "application/json", String::new()),
    }
}

/// Run the server until the process ends.
pub fn run(
    root: PathBuf,
    bind: &str,
    token: String,
    door: Option<Door>,
    tick: impl Fn(&Store) + Send + 'static,
) -> Result<(), String> {
    let server = tiny_http::Server::http(bind).map_err(|e| format!("{bind}: {e}"))?;
    eprintln!("attention: MCP at http://{bind}/mcp, ticking every 60 s");
    if let Some(d) = &door {
        eprintln!("attention: OAuth door at {}", d.resource());
    }
    let tick_root = root.clone();
    std::thread::spawn(move || loop {
        tick(&Store::new(tick_root.clone()));
        std::thread::sleep(Duration::from_secs(60));
    });
    let app = App {
        store: Store::new(root),
        token,
        door,
    };
    for mut request in server.incoming_requests() {
        let headers: Vec<(String, String)> = request
            .headers()
            .iter()
            .map(|h| {
                (
                    h.field.as_str().as_str().to_ascii_lowercase(),
                    h.value.as_str().to_string(),
                )
            })
            .collect();
        let mut body = Vec::new();
        let _ = request.as_reader().take(1 << 20).read_to_end(&mut body);
        let method = request.method().as_str().to_string();
        let url = request.url().to_string();
        let r = route(&app, &method, &url, &headers, &body);
        let mut response = tiny_http::Response::from_string(r.body).with_status_code(r.status);
        for (k, v) in r.headers {
            if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
                response.add_header(h);
            }
        }
        let _ = request.respond(response);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::temp_root;
    use crate::oauth::tests::{
        authorize_params, client, door, pairs, REDIRECT, RESOURCE, VERIFIER,
    };
    use serde_json::json;

    const TOKEN: &str = "a-long-enough-token-0123";

    fn app(with_door: bool) -> App {
        App {
            store: Store::new(temp_root("serve")),
            token: TOKEN.into(),
            door: with_door.then(door),
        }
    }

    fn h(list: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs(list)
    }

    fn encode(params: &[(String, String)]) -> String {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params)
            .finish()
    }

    fn location(r: &Reply) -> &str {
        &r.headers.iter().find(|(k, _)| *k == "Location").unwrap().1
    }

    const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

    #[test]
    fn token_door_and_no_oauth_without_config() {
        let a = app(false);
        let bearer = format!("Bearer {TOKEN}");
        assert_eq!(route(&a, "POST", "/mcp", &[], LIST.as_bytes()).status, 401);
        let ok = route(
            &a,
            "POST",
            "/mcp",
            &h(&[("authorization", &bearer)]),
            LIST.as_bytes(),
        );
        assert_eq!(ok.status, 200);
        assert!(ok.body.contains("remove_loop"));
        assert_eq!(route(&a, "GET", "/health", &[], b"").status, 200);
        assert_eq!(
            route(&a, "GET", oauth::SERVER_METADATA_PATH, &[], b"").status,
            404
        );
        assert_eq!(
            route(&a, "POST", oauth::RESOURCE_PATH, &[], LIST.as_bytes()).status,
            404
        );
    }

    #[test]
    fn full_oauth_sign_in_then_tools() {
        let a = app(true);
        let root = a.store.root().to_path_buf();
        // Unauthenticated: 401 that points at the metadata.
        let denied = route(&a, "POST", oauth::RESOURCE_PATH, &[], LIST.as_bytes());
        assert_eq!(denied.status, 401);
        assert!(denied
            .headers
            .iter()
            .any(|(k, v)| *k == "WWW-Authenticate" && v.contains("resource_metadata")));
        let meta = route(
            &a,
            "GET",
            "/.well-known/oauth-protected-resource/oauth/mcp",
            &[],
            b"",
        );
        assert!(meta.body.contains(RESOURCE));
        // Register.
        let reg = route(
            &a,
            "POST",
            oauth::REGISTER_PATH,
            &[],
            json!({"redirect_uris": [REDIRECT]}).to_string().as_bytes(),
        );
        assert_eq!(reg.status, 201);
        let c: Value = serde_json::from_str(&reg.body).unwrap();
        let c = c["client_id"].as_str().unwrap().to_string();
        assert_eq!(c, client());
        // Login page, then a wrong code, then the right one.
        let params = authorize_params(&c);
        let page = route(
            &a,
            "GET",
            &format!("{}?{}", oauth::AUTHORIZE_PATH, encode(&params)),
            &[],
            b"",
        );
        assert_eq!(page.status, 200);
        assert!(page.body.contains("login_code"));
        let mut post = params.clone();
        post.push(("login_code".into(), "AT-AAAAA-AAAAA-AAAAA".into()));
        let wrong = route(
            &a,
            "POST",
            oauth::AUTHORIZE_PATH,
            &[],
            encode(&post).as_bytes(),
        );
        assert!(wrong.status == 200 && wrong.body.contains("wrong, used or expired"));
        let login = oauth::create_login(&root).unwrap();
        post.last_mut().unwrap().1 = login;
        let back = route(
            &a,
            "POST",
            oauth::AUTHORIZE_PATH,
            &[],
            encode(&post).as_bytes(),
        );
        assert_eq!(back.status, 302);
        let to = url::Url::parse(location(&back)).unwrap();
        assert!(to.as_str().starts_with(REDIRECT));
        let code = to
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        // Token.
        let form = pairs(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("code_verifier", VERIFIER),
            ("redirect_uri", REDIRECT),
            ("client_id", &c),
        ]);
        let tok = route(&a, "POST", oauth::TOKEN_PATH, &[], encode(&form).as_bytes());
        assert_eq!(tok.status, 200);
        let tok: Value = serde_json::from_str(&tok.body).unwrap();
        let bearer = format!("Bearer {}", tok["access_token"].as_str().unwrap());
        // Tools, with the scope annotated; a foreign origin is refused.
        let list = route(
            &a,
            "POST",
            oauth::RESOURCE_PATH,
            &h(&[("authorization", &bearer)]),
            LIST.as_bytes(),
        );
        assert_eq!(list.status, 200);
        assert!(list.body.contains("securitySchemes"));
        let evil = route(
            &a,
            "POST",
            oauth::RESOURCE_PATH,
            &h(&[("authorization", &bearer), ("origin", "https://evil.test")]),
            LIST.as_bytes(),
        );
        assert_eq!(evil.status, 403);
        // The OAuth token is not the /mcp token.
        assert_eq!(
            route(
                &a,
                "POST",
                "/mcp",
                &h(&[("authorization", &bearer)]),
                LIST.as_bytes()
            )
            .status,
            401
        );
        let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"add_loop","arguments":{"kind":"task","title":"via oauth","owner":"user"}}});
        let made = route(
            &a,
            "POST",
            oauth::RESOURCE_PATH,
            &h(&[("authorization", &bearer)]),
            call.to_string().as_bytes(),
        );
        assert!(made.body.contains("via oauth"));
        assert_eq!(a.store.read().unwrap().loops.len(), 1);
    }

    #[test]
    fn a_bad_authorize_request_redirects_with_an_error_or_refuses_on_the_page() {
        let a = app(true);
        let c = client();
        let mut p = authorize_params(&c);
        p[4].1 = "plain".into();
        let r = route(
            &a,
            "GET",
            &format!("{}?{}", oauth::AUTHORIZE_PATH, encode(&p)),
            &[],
            b"",
        );
        assert_eq!(r.status, 302);
        assert!(location(&r).contains("error=invalid_request"));
        let unknown = authorize_params("nobody");
        let r = route(
            &a,
            "GET",
            &format!("{}?{}", oauth::AUTHORIZE_PATH, encode(&unknown)),
            &[],
            b"",
        );
        assert_eq!(r.status, 400);
        assert!(r.headers.iter().all(|(k, _)| *k != "Location"));
    }
}
