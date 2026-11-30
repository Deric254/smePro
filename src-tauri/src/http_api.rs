use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Response, Server};

use crate::rate_limit::RateLimiter;
use crate::report::Dimension;
use crate::{ai_assistant, ai_chat, audit, auth, backup, batches, crud, debt_settlement, excel_import, forecast, onboarding, pos, rbac, receiving, reference_data, refund, report, repack, roles, settings, stock_movement, stock_take, terms, users, xlsx_export};
use std::time::Duration;

enum ApiResponse {
    Json(u16, Value),
    Xlsx(u16, Vec<u8>, String), // status, bytes, filename
    Image(u16, Vec<u8>, String), // status, bytes, mime type
    /// A large file streamed from disk, never held in memory: status,
    /// body, exact length, download filename. Used by backups.
    Download(u16, Box<dyn std::io::Read + Send>, usize, String),
}

/// The port the local API is really listening on (0 until it is bound).
static API_PORT: AtomicU16 = AtomicU16::new(0);

/// Read by the window (the `api_port` command in lib.rs) so it talks to the right port.
pub fn api_port() -> u16 {
    API_PORT.load(Ordering::SeqCst)
}

/// Binds the requested loopback address. If that port is taken (another program, or a stuck
/// earlier copy), takes any free loopback port instead of leaving the app without a server:
/// a fixed port that is busy on one computer and free on another is what made the app work on
/// one device and not on the next.
fn bind(addr: &str) -> Result<(Server, u16), String> {
    let server = match Server::http(addr) {
        Ok(s) => s,
        Err(first) => match addr.rsplit_once(':') {
            Some((host, _)) if host == "127.0.0.1" => Server::http(format!("{host}:0"))
                .map_err(|e| format!("failed to bind local API server at {addr} ({first}) or at any free port ({e})"))?,
            _ => return Err(format!("failed to bind local API server at {addr}: {first}")),
        },
    };
    let port = server.server_addr().to_ip().map(|a| a.port()).ok_or("the local API server has no network address")?;
    Ok((server, port))
}

pub fn serve(conn: Connection, addr: &str) -> Result<(), String> {
    let (server, port) = bind(addr)?;
    API_PORT.store(port, Ordering::SeqCst);
    let addr = format!("127.0.0.1:{port}");
    let conn = Arc::new(Mutex::new(conn));
    // 5 attempts per 15-minute rolling window — generous enough that a
    // real user fumbling their password isn't locked out, tight enough
    // to make brute-forcing a password or the admin recovery code
    // impractical.
    let auth_limiter = Arc::new(RateLimiter::new(5, Duration::from_secs(15 * 60)));
    println!("[api] listening on http://{addr}");

    // THE BUG THIS FIXES: this loop used to handle each request
    // in-line, on this one accept-loop thread, so `server.incoming_
    // requests()` never advanced to the next connection until the
    // current one was fully handled. Combined with the single shared
    // `Mutex<Connection>` held for a whole request's duration, that
    // meant every request — from every user of this business, for
    // every feature, not just AI — queued strictly behind whichever
    // one request happened to be in flight. Spawning a thread per
    // request is the standard fix for a blocking server like
    // tiny_http's: the accept loop itself now only ever does the
    // cheap work of reading the request and handing it off, so it's
    // back to accepting the next connection immediately. Real
    // concurrency between requests still ultimately serializes on the
    // Mutex below where they touch the database — correct and
    // intentional, since SQLite only ever wants one writer — but they
    // no longer serialize behind the accept loop itself, and (see
    // handle_ai_ask above) the slowest single thing this app does,
    // the AI provider call, no longer holds that Mutex at all.
    for mut request in server.incoming_requests() {
        let conn = Arc::clone(&conn);
        let auth_limiter = Arc::clone(&auth_limiter);
        std::thread::spawn(move || {
            let method = request.method().clone();
            let url = request.url().to_string();

            // Only this app's own windows may use the API. A web page open in the owner's browser
            // can reach 127.0.0.1 too, so a request from any other origin, or addressed to any
            // other host name (DNS rebinding), is refused before anything else happens, the
            // owner licence routes included. No Origin header means no web page is involved.
            let origin = header_value(request.headers(), "Origin");
            let host_ok = header_value(request.headers(), "Host").map(|h| crate::local_guard::host_allowed(&h)).unwrap_or(true);
            let origin_ok = origin.as_deref().map(crate::local_guard::origin_allowed).unwrap_or(true);
            if !host_ok || !origin_ok {
                respond(request, ApiResponse::Json(403, json!({"error": "This request isn't allowed."})));
                return;
            }

            // CORS preflight — the frontend runs on a different port (Vite
            // dev server) than this API, so browsers send an OPTIONS request
            // before PUT/DELETE calls and calls with custom headers.
            if method == Method::Options {
                let headers = cors_headers(origin.as_deref());
                let response = Response::from_string("").with_status_code(204);
                let response = headers.into_iter().fold(response, |r, h| r.with_header(h));
                let _ = request.respond(response);
                return;
            }

            // The public capability card of the DericBI ecosystem: fixed text, no business data (see
            // ecosystem_card.rs). Answered before the licence gate, after the host and origin checks above.
            if method == Method::Get {
                let card_path = url.split('?').next().unwrap_or("");
                if crate::ecosystem_card::is_card_path(card_path) {
                    let card: Value = serde_json::from_str(&crate::ecosystem_card::card_json()).unwrap_or_else(|_| json!({}));
                    respond(request, ApiResponse::Json(200, card));
                    return;
                }
            }

            // Licence gate (every platform incl. Android; see licensing.rs). The local API is
            // the real gate: an unlicensed copy gets nothing from it, whatever
            // the window shows. Only the three /licence/* routes the
            // activation screen needs stay reachable; once a licence has run out the copy is
            // read-only (see licensing::is_read). The dev-only binaries
            // (feature "dev-tools", never in a release build) are not gated.
            #[cfg(not(feature = "dev-tools"))]
            {
                let gate_path = url.split('?').next().unwrap_or("");
                if gate_path.starts_with("/licence/") {
                    let mut licence_body = String::new();
                    let _ = request.as_reader().take(65_536).read_to_string(&mut licence_body);
                    let (status, payload) = crate::licensing::handle_route(method.as_str(), gate_path, &licence_body);
                    respond(request, ApiResponse::Json(status, payload));
                    return;
                }
                if let Some((status, payload)) = crate::licensing::gate_block(crate::licensing::is_read(method.as_str(), gate_path)) {
                    respond(request, ApiResponse::Json(status, payload));
                    return;
                }
            }

            let bearer = header_value(request.headers(), "Authorization")
                .and_then(|v| v.strip_prefix("Bearer ").map(|s| s.to_string()));

            // Restoring a backup streams the upload straight to disk, so
            // it is handled before the body below is read into memory
            // (that read, and the 10 MB limit that goes with it, are for
            // ordinary JSON requests).
            let path_only = url.split('?').next().unwrap_or("");
            if method == Method::Post && (path_only == "/admin/restore" || path_only == "/setup/restore") {
                let response = handle_restore(&conn, path_only, &mut request, bearer.as_deref());
                respond(request, response);
                return;
            }

            // Read at most one byte past the limit: enough to know it was
            // exceeded without first buffering an arbitrarily large body.
            let mut body_str = String::new();
            let _ = request.as_reader().take(crate::security::MAX_BODY_SIZE as u64 + 1).read_to_string(&mut body_str);

            if let Err(e) = crate::security::check_body_size(body_str.as_bytes()) {
                respond(request, ApiResponse::Json(413, json!({"error": e.to_string()})));
                return;
            }

            let business_id_header = header_value(request.headers(), "X-Business-Id");

            // AI ask and backup routes get their own handlers with
            // fine-grained locking (see handle_ai_ask's doc comment) —
            // checked before the general single-lock path below, and only
            // for those specific routes; everything else falls through
            // unchanged.
            let special_response = handle_ai_ask(&conn, &method, &url, &body_str, bearer.as_deref())
                .or_else(|| handle_backup(&conn, &method, &url, &body_str, bearer.as_deref()));

            // std::panic::catch_unwind, not a bare call — this is the
            // actual fix for the deeper problem the Mutex recovery above
            // only partly addresses: if route() (or anything it calls,
            // across every module this server touches) panics, an
            // uncaught panic used to unwind straight out of the accept
            // loop, ending server.incoming_requests() entirely and
            // killing the whole server. Now that each request runs on
            // its own spawned thread, an uncaught panic would otherwise
            // just silently kill THAT thread with no response ever sent
            // — still a hung request from the caller's point of view.
            // Catching it here means one request that hits an
            // unexpected panic becomes a clean 500 response instead.
            // AssertUnwindSafe is genuinely safe here, not just
            // silencing the compiler: rusqlite::Connection isn't
            // UnwindSafe by default (it wraps a raw C pointer via FFI),
            // but a panic mid-request just means whatever SQL transaction
            // was in flight never commits — SQLite's own atomicity
            // guarantees mean nothing partial is ever left behind, so the
            // connection is genuinely still valid and safe to keep using
            // for the next request, which is exactly why the Mutex
            // recovery above (poisoned.into_inner()) is also correct
            // rather than a workaround.
            let response = match special_response {
                Some(r) => r,
                None => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut conn_guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    route(&mut conn_guard, &method, &url, &body_str, bearer.as_deref(), business_id_header.as_deref(), &auth_limiter)
                }))
                .unwrap_or_else(|_| {
                    eprintln!("[api] a request handler panicked — recovered, server continues serving other requests");
                    ApiResponse::Json(500, json!({"error": "internal server error"}))
                }),
            };
            respond(request, response);
        });
    }
    Ok(())
}

/// Adds the CORS and security headers every response carries and sends it.
fn send<R: std::io::Read>(request: tiny_http::Request, response: Response<R>) {
    let origin = header_value(request.headers(), "Origin");
    let response = cors_headers(origin.as_deref()).into_iter().fold(response, |r, h| r.with_header(h));
    let response = crate::security::security_headers().into_iter().fold(response, |r, (name, value)| {
        r.with_header(Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap())
    });
    let _ = request.respond(response);
}

fn respond(request: tiny_http::Request, response: ApiResponse) {
    match response {
        ApiResponse::Json(status, payload) => {
            let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
            send(request, Response::from_string(payload.to_string()).with_status_code(status).with_header(header));
        }
        ApiResponse::Xlsx(status, bytes, filename) => {
            let ctype = Header::from_bytes(
                &b"Content-Type"[..],
                &b"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"[..],
            ).unwrap();
            let disposition = Header::from_bytes(
                &b"Content-Disposition"[..],
                format!("attachment; filename=\"{filename}\"").as_bytes(),
            ).unwrap();
            send(request, Response::from_data(bytes).with_status_code(status).with_header(ctype).with_header(disposition));
        }
        ApiResponse::Image(status, bytes, mime) => {
            let ctype = Header::from_bytes(&b"Content-Type"[..], mime.as_bytes()).unwrap();
            send(request, Response::from_data(bytes).with_status_code(status).with_header(ctype));
        }
        ApiResponse::Download(status, body, len, filename) => {
            let ctype = Header::from_bytes(&b"Content-Type"[..], &b"application/octet-stream"[..]).unwrap();
            let disposition = Header::from_bytes(
                &b"Content-Disposition"[..],
                format!("attachment; filename=\"{filename}\"").as_bytes(),
            ).unwrap();
            send(request, Response::new(tiny_http::StatusCode(status), vec![ctype, disposition], body, Some(len), None));
        }
    }
}

/// CORS names the one allowed window instead of `*`. The API is bound to 127.0.0.1, but any web
/// page in the owner's browser could otherwise read its answers, owner licence routes included.
/// Requests from other origins never get here (see the check at the top of `serve`); they and
/// requests with no Origin get no CORS headers, which is all a non-browser caller needs.
fn cors_headers(origin: Option<&str>) -> Vec<Header> {
    match origin.filter(|o| crate::local_guard::origin_allowed(o)) {
        Some(o) => vec![
            Header::from_bytes(&b"Access-Control-Allow-Origin"[..], o.as_bytes()).unwrap(),
            Header::from_bytes(&b"Vary"[..], &b"Origin"[..]).unwrap(),
            Header::from_bytes(&b"Access-Control-Allow-Methods"[..], &b"GET, POST, PUT, DELETE, OPTIONS"[..]).unwrap(),
            Header::from_bytes(&b"Access-Control-Allow-Headers"[..], &b"Content-Type, Authorization, X-Business-Id, X-Backup-Passphrase"[..]).unwrap(),
        ],
        None => vec![],
    }
}

fn header_value(headers: &[Header], name: &str) -> Option<String> {
    headers.iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str().to_string())
}

fn json_body(body: &str) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str(body) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn query_params(url: &str) -> HashMap<String, String> {
    url.split_once('?')
        .map(|(_, q)| {
            q.split('&')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_string(), urlish_decode(v)))
                .collect()
        })
        .unwrap_or_default()
}

/// Minimal `%XX` + `+` decoder — good enough for the query strings this
/// local API generates and receives; not meant as a general URL library.
fn urlish_decode(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '+' => out.push(' '),
            '%' => {
                let hex: String = chars.by_ref().take(2).collect();
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    out.push(byte as char);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Handles `POST /admin/backup` outside the single whole-request lock
/// `route()` uses: copying the database can take a long time on a large
/// business, and every other request, from every other user, queues on
/// that lock. The lock is held only to check who is asking and to write
/// the audit entry; the copy itself runs on its own connection (see
/// backup.rs) and the file is streamed back, never held in memory.
fn handle_backup(
    conn: &Arc<Mutex<Connection>>,
    method: &Method,
    url: &str,
    body: &str,
    bearer: Option<&str>,
) -> Option<ApiResponse> {
    if *method != Method::Post || url.split('?').next() != Some("/admin/backup") {
        return None;
    }
    let token = match bearer {
        Some(t) => t,
        None => return Some(json_err(401, "missing Authorization: Bearer <token>")),
    };
    let passphrase = match json_body(body).and_then(|o| o.get("passphrase").and_then(Value::as_str).map(String::from)) {
        Some(p) => p,
        None => return Some(json_err(400, "a passphrase is required to create a backup")),
    };

    let (user_id, business_id, db_path) = {
        let guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match crate::security::check_session_expired(&guard, token) {
            Ok(true) => return Some(json_err(401, "session expired due to inactivity, please log in again")),
            Ok(false) => {}
            Err(e) => return Some(json_err(500, &e.to_string())),
        }
        let (user_id, business_id) = match auth::current_user(&guard, token) {
            Ok(pair) => pair,
            Err(e) => return Some(json_err(401, &e.to_string())),
        };
        if let Err(e) = rbac::require_owner(&guard, &user_id) {
            return Some(json_err(403, &e.to_string()));
        }
        match backup::db_file_path(&guard) {
            Ok(path) => (user_id, business_id, path),
            Err(e) => return Some(json_err(500, &e.to_string())),
        }
    };

    let file = match backup::create_backup(&db_path, &passphrase) {
        Ok(f) => f,
        Err(e) => return Some(json_err(500, &e.to_string())),
    };
    let len = match usize::try_from(file.total_len()) {
        Ok(l) => l,
        Err(_) => return Some(json_err(500, "this database is too large to back up on this device")),
    };
    let reader = match file.into_reader() {
        Ok(r) => r,
        Err(e) => return Some(json_err(500, &e.to_string())),
    };
    {
        let guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = audit::log(&guard, &business_id, Some(&user_id), "_backup", "create", None, None);
    }
    let filename = format!("sme-pro-backup-{}.smebak", chrono::Local::now().format("%Y-%m-%d"));
    Some(ApiResponse::Download(200, Box::new(reader), len, filename))
}

/// Handles `POST /admin/restore` (Owner, from inside the app) and
/// `POST /setup/restore` (a fresh install with no business yet — the real
/// disaster-recovery path: a dead drive leaves nothing to log into, so
/// this must work before any account exists, and closes the instant a
/// business does). The request body IS the backup file, streamed to disk
/// as it arrives — see backup.rs — and the passphrase travels in the
/// percent-encoded `X-Backup-Passphrase` header.
///
/// What actually gates the unauthenticated setup route from being a
/// free-for-all: the payload must be a backup that decrypts with the
/// passphrase and is shaped like a real SME Pro database — only someone
/// who actually has the backup file could produce that.
fn handle_restore(
    conn: &Arc<Mutex<Connection>>,
    path: &str,
    request: &mut tiny_http::Request,
    bearer: Option<&str>,
) -> ApiResponse {
    let passphrase = match header_value(request.headers(), "X-Backup-Passphrase").map(|v| backup::decode_passphrase_header(&v)) {
        Some(Ok(p)) => p,
        Some(Err(e)) => return json_err(400, &e.to_string()),
        None => return json_err(400, "the backup passphrase is required"),
    };

    let (audit_who, db_path) = {
        let guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let who = if path == "/admin/restore" {
            let token = match bearer {
                Some(t) => t,
                None => return json_err(401, "missing Authorization: Bearer <token>"),
            };
            match crate::security::check_session_expired(&guard, token) {
                Ok(true) => return json_err(401, "session expired due to inactivity, please log in again"),
                Ok(false) => {}
                Err(e) => return json_err(500, &e.to_string()),
            }
            let (user_id, business_id) = match auth::current_user(&guard, token) {
                Ok(pair) => pair,
                Err(e) => return json_err(401, &e.to_string()),
            };
            if let Err(e) = rbac::require_owner(&guard, &user_id) {
                return json_err(403, &e.to_string());
            }
            Some((user_id, business_id))
        } else {
            match crate::business_panel::any_business_exists(&guard) {
                Ok(true) => return json_err(409, "this install already has a business set up — use Admin \u{2192} Backup to restore from within the app instead"),
                Ok(false) => {}
                Err(e) => return json_err(500, &e.to_string()),
            }
            None
        };
        match backup::db_file_path(&guard) {
            Ok(db_path) => (who, db_path),
            Err(e) => return json_err(500, &e.to_string()),
        }
    };

    let body_len = request.body_length();
    let reader = request.as_reader();
    if let Err(e) = backup::stage_restore(&db_path, reader, body_len, &passphrase) {
        // Read the rest of the upload so the client gets this message
        // instead of a dropped connection.
        let _ = std::io::copy(reader, &mut std::io::sink());
        return json_err(400, &e.to_string());
    }
    if let Some((user_id, business_id)) = audit_who {
        let guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = audit::log(&guard, &business_id, Some(&user_id), "_backup", "restore_staged", None, None);
    }
    ApiResponse::Json(200, json!({"staged": true, "message": "Restore staged. Restart the app to complete it."}))
}

/// Handles the AI-ask route (`POST /ai/sessions/{id}/ask`) with
/// fine-grained locking instead of the single whole-request lock
/// `route()` below uses for everything else. See ai_assistant.rs's
/// `PreparedAiCall` doc comment for why: the outbound call to the AI
/// provider can take several seconds (up to its own 30s timeout —
/// see TOTAL_BUDGET in ai_assistant.rs), and this server shares one `Mutex<Connection>`
/// across every request. Holding that lock for the network call's
/// whole duration would freeze every other endpoint, for every
/// user, for that long — which is exactly what used to happen here.
/// This function does its DB reads (auth, session history,
/// provider/key/model resolution) under a brief lock, drops it,
/// makes the network call with NO lock held, then re-locks briefly
/// to persist the answer.
///
/// Returns `None` for any request that isn't this route, so
/// `serve()` below falls through to the normal `route()` dispatch
/// unchanged for everything else. (This used to also handle the
/// legacy sessionless `POST /ai/ask` route; that had no frontend
/// caller or test coverage and was removed.)
fn handle_ai_ask(
    conn: &Arc<Mutex<Connection>>,
    method: &Method,
    url: &str,
    body: &str,
    bearer: Option<&str>,
) -> Option<ApiResponse> {
    let path = url.split('?').next().unwrap_or("");
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    let session_id: String =
        if parts.len() == 4 && parts[0] == "ai" && parts[1] == "sessions" && parts[3] == "ask" && *method == Method::Post {
            parts[2].to_string()
        } else {
            return None;
        };

    let token = match bearer {
        Some(t) => t,
        None => return Some(json_err(401, "missing Authorization: Bearer <token>")),
    };
    let question = match json_body(body).and_then(|o| o.get("question").and_then(Value::as_str).map(|s| s.to_string())) {
        Some(q) if !q.trim().is_empty() => q,
        _ => return Some(json_err(400, "'question' is required")),
    };

    // ---- Phase 1: DB reads only — auth, session history, provider
    // config. Lock held only for this block. ----
    let (user_id, business_id, history, prepared) = {
        let guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match crate::security::check_session_expired(&guard, token) {
            Ok(true) => return Some(json_err(401, "session expired due to inactivity, please log in again")),
            Ok(false) => {}
            Err(e) => return Some(json_err(500, &e.to_string())),
        }
        let (user_id, business_id) = match auth::current_user(&guard, token) {
            Ok(pair) => pair,
            Err(e) => return Some(json_err(401, &e.to_string())),
        };
        let history = match ai_chat::history_for_provider(&guard, &business_id, &user_id, &session_id) {
            Ok(h) => h,
            Err(e) => return Some(json_err(404, &e.to_string())),
        };
        let prepared = match ai_assistant::prepare(&guard, &business_id, &user_id) {
            Ok(p) => p,
            Err(e) => return Some(json_err(502, &e.to_string())),
        };
        (user_id, business_id, history, prepared)
        // `guard` drops here, at the end of this block — the lock is
        // released before the network call below ever starts.
    };

    // ---- Phase 2: the actual provider call. NO lock held — every
    // other endpoint, for every other user, keeps working normally
    // while this is in flight. ----
    let answer = match ai_assistant::send(&prepared, &question, &history) {
        Ok(a) => a,
        Err(e) => return Some(json_err(502, &e.to_string())),
    };

    // ---- Phase 3: persist the turn and compute the pulse. Brief
    // lock again, released as soon as this block ends. ----
    let mut guard = conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // record_turn persists the real `answer` text only — the pulse
    // below is computed fresh and attached to the response alone,
    // never folded into the stored message. If it were saved into
    // that same field, it would become part of the conversation
    // history resent to the provider on every future turn (see
    // history_for_provider) — wasted tokens narrating stats the
    // model doesn't need to see again.
    if let Err(e) = ai_chat::record_turn(&mut guard, &business_id, &user_id, &session_id, &question, &answer.text) {
        return Some(json_err(400, &e.to_string()));
    }
    let pulse = crate::business_pulse::compute(&guard, &business_id, &user_id);
    Some(ApiResponse::Json(200, json!({"answer": answer.text, "source": answer.source, "session_id": session_id, "business_pulse": pulse})))
}

fn route(
    conn: &mut Connection,
    method: &Method,
    url: &str,
    body: &str,
    bearer: Option<&str>,
    business_id_header: Option<&str>,
    auth_limiter: &RateLimiter,
) -> ApiResponse {
    let path = url.split('?').next().unwrap_or("");
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty()).collect();

    // ---- Public routes ----

    // First-run setup: GET /setup/status tells the frontend whether to
    // show the "create your business" screen or the normal login screen.
    if parts.as_slice() == ["setup", "status"] && *method == Method::Get {
        return match crate::business_panel::any_business_exists(conn) {
            Ok(exists) => ApiResponse::Json(200, json!({"has_business": exists})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }

    // GET /terms — public, no auth: a user must be able to read the
    // current Terms & Conditions before logging in, not only after.
    // See terms.rs for the text/version themselves; the two
    // `/auth/*login` routes below report whether the CURRENT user has
    // already accepted this same version, and `POST /terms/accept`
    // (protected route, below) is how they record accepting it.
    if parts.as_slice() == ["terms"] && *method == Method::Get {
        return ApiResponse::Json(200, json!({"version": terms::TERMS_VERSION, "text": terms::TERMS_TEXT}));
    }

    // GET /setup/diagnostics — NOT used by the frontend at all. Exists
    // purely so a real device's actual runtime state can be inspected
    // directly (e.g. by opening this URL in the phone's browser, or via
    // Ask AI) instead of guessing at it remotely. Specifically added to
    // chase down a real bug: onboarding's apply_business_type() silently
    // no-ops for any module whose JSON file isn't found at
    // `crate::modules_dir()` on this device — no error, no log, nothing
    // gets enabled. This surfaces the exact resolved path and whether it
    // actually contains the expected files, which is the one piece of
    // this bug that can't be determined by reading source code alone —
    // it depends on how Tauri's resource_dir() resolves and what
    // actually got bundled into THIS specific build, on THIS specific
    // platform. Public/no-auth on purpose, matching the other /setup/*
    // routes above — nothing here is business data, just this
    // installation's own filesystem paths.
    if parts.as_slice() == ["setup", "diagnostics"] && *method == Method::Get {
        let dir = crate::modules_dir();
        let dir_exists = dir.is_dir();
        let entries: Vec<String> = if dir_exists {
            std::fs::read_dir(&dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().to_string()))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        return ApiResponse::Json(
            200,
            json!({
                "modules_dir": dir.to_string_lossy(),
                "modules_dir_exists": dir_exists,
                "modules_dir_entries": entries,
            }),
        );
    }

    // GET /setup/business-id — resolves the business ID automatically
    // for the normal case (one install, one business), so the login
    // screen never has to ask someone to know or paste a raw UUID just
    // to sign in. Public/no-auth on purpose: a business ID is a routing
    // key, not a secret — the password is what actually protects the
    // account. Returns null (not an error) when there's more than one
    // business in this database, which the frontend treats as "ask for
    // it explicitly" rather than silently guessing.
    if parts.as_slice() == ["setup", "business-id"] && *method == Method::Get {
        return match crate::business_panel::resolve_single_business_id(conn) {
            Ok(id) => ApiResponse::Json(200, json!({"business_id": id})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }

    // GET /setup/branding — public and pre-auth on purpose: the login
    // screen needs to show a business's own logo and name BEFORE
    // anyone has signed in (that's the entire point — a returning
    // owner should see their own shop's identity looking back at them
    // on the sign-in screen, not a generic placeholder). Not a
    // security concern to expose without a session — a business's own
    // logo/name isn't sensitive, same reasoning already applied to
    // resolving the business ID itself above.
    if parts.as_slice() == ["setup", "branding"] && *method == Method::Get {
        let business_id = match crate::business_panel::resolve_single_business_id(conn) {
            Ok(Some(id)) => id,
            Ok(None) => return ApiResponse::Json(200, json!({"name": null, "logo_url": null, "slogan": null})),
            Err(e) => return json_err(500, &e.to_string()),
        };
        return match crate::business_branding::get_branding(conn, &business_id) {
            Ok(v) => {
                // get_branding() returns the full stored filesystem
                // path in logo_path — not directly usable by a
                // frontend <img> tag. The /uploads/{filename} route
                // only wants the filename portion, joining it with the
                // real app data dir itself — so that's what this
                // derives and exposes as logo_url instead of leaking
                // the raw filesystem path to the client.
                let logo_url = v.get("logo_path").and_then(|p| p.as_str()).and_then(|p| {
                    std::path::Path::new(p).file_name().map(|f| format!("/uploads/{}", f.to_string_lossy()))
                });
                ApiResponse::Json(200, json!({
                    "name": v.get("name"),
                    "slogan": v.get("slogan"),
                    "logo_url": logo_url,
                }))
            }
            Err(_) => ApiResponse::Json(200, json!({"name": null, "logo_url": null, "slogan": null})),
        };
    }

    // GET /uploads/{filename} — serves the actual logo image bytes.
    // Public for the same reason /setup/branding above is: the login
    // screen's <img> tag has no way to attach an Authorization header,
    // and a business's own logo file isn't sensitive data. Path
    // traversal is guarded inside serve_logo() itself, not here.
    if parts.len() == 2 && parts[0] == "uploads" && *method == Method::Get {
        let app_data_dir = std::path::PathBuf::from(
            std::env::var("SME_APP_DATA_DIR").unwrap_or_else(|_| "./".to_string())
        );
        let file_path = app_data_dir.join("uploads").join(parts[1]);
        return match crate::business_branding::serve_logo(&file_path.to_string_lossy(), &app_data_dir) {
            Ok((mime, bytes)) => ApiResponse::Image(200, bytes, mime),
            Err(e) => json_err(404, &e.to_string()),
        };
    }

    // POST /setup/create-business — the ONE public write endpoint in
    // this whole API, because on a genuinely fresh install there is no
    // user yet to authenticate as. Guarded by refusing to run a second
    // time the moment any business exists, so it can't be replayed to
    // create a rogue additional business without authentication.
    if parts.as_slice() == ["setup", "create-business"] && *method == Method::Post {
        match crate::business_panel::any_business_exists(conn) {
            Ok(true) => return json_err(409, "setup has already been completed on this install"),
            Ok(false) => {}
            Err(e) => return json_err(500, &e.to_string()),
        }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let g = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("");

        let business_name = g("business_name");
        let currency = if g("currency").is_empty() { "USD" } else { g("currency") };
        let timezone = if g("timezone").is_empty() { "UTC" } else { g("timezone") };
        let business_type = g("business_type");
        let owner_username = g("owner_username");
        let owner_password = g("owner_password");
        let (sq1, sa1, sq2, sa2) = (g("security_q1"), g("security_a1"), g("security_q2"), g("security_a2"));

        if business_name.is_empty() || owner_username.is_empty() || owner_password.is_empty() {
            return json_err(400, "business_name, owner_username, and owner_password are all required");
        }
        if let Err(e) = crate::security::validate_password(owner_password) {
            return json_err(400, &format!("owner_password {e}"));
        }
        if sq1.is_empty() || sa1.is_empty() || sq2.is_empty() || sa2.is_empty() {
            return json_err(400, "both security questions and answers are required — this is the account's forgot-password path");
        }

        let business_id = match crate::business_panel::create_business(conn, business_name, currency, timezone) {
            Ok(id) => id,
            Err(e) => return json_err(500, &e.to_string()),
        };

        if !business_type.is_empty() {
            if let Err(e) = crate::onboarding::apply_business_type(conn, &business_id, business_type) {
                return json_err(400, &e.to_string());
            }
        }

        let password_hash = match auth::hash_secret(owner_password) { Ok(h) => h, Err(e) => return json_err(500, &e.to_string()) };
        let owner_id = match crate::business_panel::add_user(conn, &business_id, owner_username, &password_hash, "Owner") {
            Ok(id) => id,
            Err(e) => return json_err(500, &e.to_string()),
        };
        if let Err(e) = auth::set_security_questions(conn, &owner_id, sq1, sa1, sq2, sa2) {
            return json_err(500, &e.to_string());
        }

        let admin_code = crate::business_panel::generate_admin_code();
        let admin_code_hash = match auth::hash_secret(&admin_code) { Ok(h) => h, Err(e) => return json_err(500, &e.to_string()) };
        if let Err(e) = crate::business_panel::set_admin_recovery_code(conn, &business_id, &admin_code_hash) {
            return json_err(500, &e.to_string());
        }

        return ApiResponse::Json(201, json!({
            "business_id": business_id,
            "owner_id": owner_id,
            "admin_recovery_code": admin_code,
            "warning": "Save this admin recovery code now — it is shown exactly once and cannot be retrieved later."
        }));
    }

    if parts.as_slice() == ["auth", "login"] && *method == Method::Post {
        let biz = match business_id_header { Some(b) => b, None => return json_err(400, "X-Business-Id header required") };
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "body must be JSON with username/password") };
        let username = obj.get("username").and_then(Value::as_str).unwrap_or("");
        let password = obj.get("password").and_then(Value::as_str).unwrap_or("");

        let limiter_key = format!("login:{biz}:{username}");
        if let Err(retry_after) = auth_limiter.check(&limiter_key) {
            return json_err(429, &format!("too many login attempts, try again in {retry_after} seconds"));
        }
        let logged_in_user_id = match auth::verify_password(conn, biz, username, password) {
            Ok(id) => id,
            Err(e) => {
                let _ = audit::log(conn, biz, None, "_auth", "login_failed", None, Some(&json!({"username": username})));
                return json_err(401, &e.to_string());
            }
        };
        auth_limiter.reset(&limiter_key);

        return match auth::create_session(conn, &logged_in_user_id, biz) {
            Ok(token) => {
                let _ = audit::log(conn, biz, Some(&logged_in_user_id), "_auth", "login_success", None, None);
                // Reported right alongside the token, not as a separate
                // round-trip: the frontend needs this the instant login
                // succeeds, to decide whether to show the blocking
                // acceptance screen before anything else renders. See
                // terms.rs — false for a user who has never accepted,
                // or who accepted an older version since superseded.
                let terms_accepted = terms::accepted_current(conn, &logged_in_user_id).unwrap_or(false);
                ApiResponse::Json(200, json!({"token": token, "terms_accepted": terms_accepted}))
            }
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    // GET, not POST — this only ever reads question text, never
    // touches a password or an answer. Checked BEFORE the POST route
    // below so both share one code path's worth of routing logic for
    // this same URL. Shares the EXACT SAME rate-limit key as the
    // answer-submission endpoint below (not a separate bucket) — an
    // attacker could otherwise hammer this lookup alone, unlimited, to
    // probe which usernames exist, even with the answer-submission
    // endpoint properly rate-limited on its own.
    if parts.as_slice() == ["auth", "recover", "security-questions"] && *method == Method::Get {
        let biz = match business_id_header { Some(b) => b, None => return json_err(400, "X-Business-Id header required") };
        let q = query_params(url);
        let username = q.get("username").map(|s| s.as_str()).unwrap_or("");

        let limiter_key = format!("recover-sq:{biz}:{username}");
        if let Err(retry_after) = auth_limiter.check(&limiter_key) {
            return json_err(429, &format!("too many recovery attempts, try again in {retry_after} seconds"));
        }
        return match auth::get_security_questions(conn, biz, username) {
            Ok((q1, q2)) => ApiResponse::Json(200, json!({"question1": q1, "question2": q2})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.as_slice() == ["auth", "recover", "security-questions"] && *method == Method::Post {
        let biz = match business_id_header { Some(b) => b, None => return json_err(400, "X-Business-Id header required") };
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let g = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("");

        let limiter_key = format!("recover-sq:{biz}:{}", g("username"));
        if let Err(retry_after) = auth_limiter.check(&limiter_key) {
            return json_err(429, &format!("too many recovery attempts, try again in {retry_after} seconds"));
        }
        return match auth::recover_via_security_questions(conn, biz, g("username"), g("answer1"), g("answer2"), g("new_password")) {
            Ok(()) => { auth_limiter.reset(&limiter_key); ApiResponse::Json(200, json!({"reset": true})) }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.as_slice() == ["auth", "recover", "admin-code"] && *method == Method::Post {
        let biz = match business_id_header { Some(b) => b, None => return json_err(400, "X-Business-Id header required") };
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let g = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("");

        let limiter_key = format!("recover-admin:{biz}");
        if let Err(retry_after) = auth_limiter.check(&limiter_key) {
            return json_err(429, &format!("too many recovery attempts, try again in {retry_after} seconds"));
        }
        return match auth::recover_via_admin_code(conn, biz, g("admin_code"), g("username"), g("new_password")) {
            Ok(()) => { auth_limiter.reset(&limiter_key); ApiResponse::Json(200, json!({"reset": true})) }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Protected routes ----
    let token = match bearer { Some(t) => t, None => return json_err(401, "missing Authorization: Bearer <token>") };
    match crate::security::check_session_expired(conn, token) {
        Ok(true) => return json_err(401, "session expired due to inactivity, please log in again"),
        Ok(false) => {}
        Err(e) => return json_err(500, &e.to_string()),
    }
    let (user_id, business_id) = match auth::current_user(conn, token) {
        Ok(pair) => pair,
        Err(e) => return json_err(401, &e.to_string()),
    };

    if parts.as_slice() == ["auth", "logout"] && *method == Method::Post {
        return match auth::logout(conn, token) { Ok(()) => ApiResponse::Json(200, json!({"logged_out": true})), Err(e) => json_err(400, &e.to_string()) };
    }

    // POST /terms/accept — records that the CURRENT user (from the
    // session token, not from anything the request body could spoof)
    // has accepted the current version. See terms.rs.
    if parts.as_slice() == ["terms", "accept"] && *method == Method::Post {
        return match terms::accept(conn, &user_id) {
            Ok(()) => ApiResponse::Json(200, json!({"version": terms::TERMS_VERSION, "accepted": true})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }

    // GET /auth/me — who is currently signed in, right now, from the
    // token alone. Every authenticated user can call this regardless
    // of their RBAC permissions (unlike /users, which lists everyone
    // and is properly permission-gated) — a user always has the right
    // to know their own username and role, that isn't a privileged
    // fact about them. Exists specifically because login only ever
    // returned a bare session token, with no way for the frontend to
    // show a real account menu (name, role) without this.
    if parts.as_slice() == ["auth", "me"] && *method == Method::Get {
        let result = conn.query_row(
            "SELECT u.username, r.name, u.role_id, b.name
             FROM users u
             JOIN roles r ON r.id = u.role_id
             JOIN businesses b ON b.id = u.business_id
             WHERE u.id = ?1",
            rusqlite::params![user_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?)),
        );
        return match result {
            Ok((username, role_name, role_id, business_name)) => ApiResponse::Json(200, json!({
                "username": username,
                "role_name": role_name,
                "role_id": role_id,
                "business_name": business_name,
            })),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    // GET /auth/me/capabilities — see rbac::my_capabilities for the
    // reasoning; this route is just that function, serialized.
    if parts.as_slice() == ["auth", "me", "capabilities"] && *method == Method::Get {
        return match rbac::my_capabilities(conn, &business_id, &user_id) {
            Ok(caps) => ApiResponse::Json(200, json!(caps)),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    if parts.as_slice() == ["business"] && *method == Method::Get {
        let result: rusqlite::Result<(String, String, Option<String>, Option<String>)> = conn.query_row(
            "SELECT name, currency, logo_path, slogan FROM businesses WHERE id = ?1",
            rusqlite::params![business_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        );
        return match result {
            Ok((name, currency, logo_path, slogan)) => ApiResponse::Json(200, json!({"name": name, "currency": currency, "logo_path": logo_path, "slogan": slogan})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }

    // ---- Users — Owner-only. Missing entirely before this: the only
    // user ever created was the first-run Owner. ----
    if parts.as_slice() == ["users"] && *method == Method::Get {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        return match users::list_users(conn, &business_id) { Ok(v) => ApiResponse::Json(200, json!({"users": v})), Err(e) => json_err(500, &e.to_string()) };
    }
    if parts.as_slice() == ["users"] && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let g = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("");
        return match users::create_user(conn, &business_id, g("username"), g("password"), g("role_id"), users::SecurityQuestions {
            q1: g("security_q1"), a1: g("security_a1"), q2: g("security_q2"), a2: g("security_a2"),
        }) {
            Ok(id) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_users", "create_user", Some(&id), Some(&json!({"username": g("username")})));
                ApiResponse::Json(201, json!({"id": id}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "users" && parts[2] == "role" && *method == Method::Put {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let target_user_id = parts[1];
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let role_id = obj.get("role_id").and_then(Value::as_str).unwrap_or("");
        return match users::set_role(conn, &business_id, target_user_id, role_id) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_users", "set_role", Some(target_user_id), Some(&json!({"role_id": role_id})));
                ApiResponse::Json(200, json!({"ok": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 2 && parts[0] == "users" && *method == Method::Delete {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let target_user_id = parts[1];
        return match users::deactivate_user(conn, &business_id, target_user_id) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_users", "deactivate_user", Some(target_user_id), None);
                ApiResponse::Json(200, json!({"deactivated": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Roles & permissions — fully user-manageable, "Owner" is the
    // only fixed name anywhere in this system. Reading the role list is
    // safe for any authenticated user (it's what a "who can do what"
    // screen needs), structural changes are Owner-only. ----
    if parts.as_slice() == ["roles"] && *method == Method::Get {
        return match roles::list_roles(conn, &business_id) { Ok(v) => ApiResponse::Json(200, json!({"roles": v})), Err(e) => json_err(500, &e.to_string()) };
    }
    if parts.as_slice() == ["roles"] && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        return match roles::create_role(conn, &business_id, name) {
            Ok(id) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_roles", "create_role", Some(&id), Some(&json!({"name": name})));
                ApiResponse::Json(201, json!({"id": id}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 2 && parts[0] == "roles" && *method == Method::Delete {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let role_id = parts[1];
        return match roles::delete_role(conn, &business_id, role_id) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_roles", "delete_role", Some(role_id), None);
                ApiResponse::Json(200, json!({"deleted": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "roles" && parts[2] == "admin-flag" && *method == Method::Put {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let role_id = parts[1];
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let can_administer = obj.get("can_administer").and_then(Value::as_bool).unwrap_or(false);
        return match roles::set_admin_flag(conn, &business_id, role_id, can_administer) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_roles", "set_admin_flag", Some(role_id), Some(&json!({"can_administer": can_administer})));
                ApiResponse::Json(200, json!({"ok": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "roles" && parts[2] == "reports-flag" && *method == Method::Put {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let role_id = parts[1];
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let can_view_reports = obj.get("can_view_reports").and_then(Value::as_bool).unwrap_or(false);
        return match roles::set_reports_flag(conn, &business_id, role_id, can_view_reports) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_roles", "set_reports_flag", Some(role_id), Some(&json!({"can_view_reports": can_view_reports})));
                ApiResponse::Json(200, json!({"ok": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "roles" && parts[2] == "permissions" && *method == Method::Get {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let role_id = parts[1];
        return match roles::get_permissions(conn, &business_id, role_id) { Ok(v) => ApiResponse::Json(200, v), Err(e) => json_err(400, &e.to_string()) };
    }
    if parts.len() == 3 && parts[0] == "roles" && parts[2] == "permissions" && *method == Method::Put {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let role_id = parts[1].to_string();
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let module_id = obj.get("module_id").and_then(Value::as_str).unwrap_or("").to_string();
        let actions: Vec<String> = obj
            .get("actions")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        if module_id.is_empty() { return json_err(400, "module_id is required"); }
        return match roles::set_permissions(conn, &business_id, &role_id, &module_id, &actions) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_roles", "set_permissions", Some(&role_id), Some(&json!({"module_id": module_id, "actions": actions})));
                ApiResponse::Json(200, json!({"ok": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Units of measure — user-addable master data, referenced by
    // any module field with `"type": "unit"`. Reading is open to any
    // authenticated user (needed to populate a dropdown on the create
    // form); managing the list requires admin tier. ----
    if parts.as_slice() == ["units"] && *method == Method::Get {
        return match reference_data::list_units(conn, &business_id) { Ok(v) => ApiResponse::Json(200, json!({"units": v})), Err(e) => json_err(500, &e.to_string()) };
    }
    if parts.as_slice() == ["units"] && *method == Method::Post {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        let abbr = obj.get("abbreviation").and_then(Value::as_str);
        return match reference_data::create_unit(conn, &business_id, name, abbr) {
            Ok(id) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_units", "create", Some(&id), Some(&json!({"name": name})));
                ApiResponse::Json(201, json!({"id": id}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 2 && parts[0] == "units" && *method == Method::Delete {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        let unit_id = parts[1];
        return match reference_data::delete_unit(conn, &business_id, unit_id) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_units", "delete", Some(unit_id), None);
                ApiResponse::Json(200, json!({"deleted": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Currencies — same pattern as units. ----
    if parts.as_slice() == ["currencies"] && *method == Method::Get {
        return match reference_data::list_currencies(conn, &business_id) { Ok(v) => ApiResponse::Json(200, json!({"currencies": v})), Err(e) => json_err(500, &e.to_string()) };
    }
    if parts.as_slice() == ["currencies"] && *method == Method::Post {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let code = obj.get("code").and_then(Value::as_str).unwrap_or("");
        let symbol = obj.get("symbol").and_then(Value::as_str);
        let name = obj.get("name").and_then(Value::as_str);
        return match reference_data::create_currency(conn, &business_id, code, symbol, name) {
            Ok(id) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_currencies", "create", Some(&id), Some(&json!({"code": code})));
                ApiResponse::Json(201, json!({"id": id}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 2 && parts[0] == "currencies" && *method == Method::Delete {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        let currency_id = parts[1];
        return match reference_data::delete_currency(conn, &business_id, currency_id) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_currencies", "delete", Some(currency_id), None);
                ApiResponse::Json(200, json!({"deleted": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Settings — generic key/value (theme, locale, etc). ----
    if parts.as_slice() == ["settings"] && *method == Method::Get {
        return match settings::get_all(conn, &business_id) { Ok(v) => ApiResponse::Json(200, v), Err(e) => json_err(500, &e.to_string()) };
    }
    if parts.as_slice() == ["settings"] && *method == Method::Put {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let key = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let value = obj.get("value").and_then(Value::as_str).unwrap_or("");
        return match settings::set(conn, &business_id, key, value) {
            Ok(()) => {
                // The audit trail is readable in the admin UI: never write a secret into it.
                let logged_value = if key.ends_with("_api_key") { "[redacted]" } else { value };
                let _ = audit::log(conn, &business_id, Some(&user_id), "_settings", "set", None, Some(&json!({"key": key, "value": logged_value})));
                ApiResponse::Json(200, json!({"ok": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // GET /ai/settings — admin-only. The provider table (labels, defaults,
    // which have a key) comes from ai_assistant.rs, the single source of
    // truth; keys are never returned, only whether one is set. Saving a key
    // or model goes through the existing admin-gated PUT /settings, using
    // "ai_<provider>_api_key" / "ai_<provider>_model".
    if parts.as_slice() == ["ai", "settings"] && *method == Method::Get {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        return ApiResponse::Json(200, ai_assistant::settings_view(conn, &business_id));
    }

    // GET /modules/{id}/import-template — a downloadable .xlsx with
    // this module's real field names as headers, so what comes back
    // via /import-excel below is unambiguous.
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "import-template" && *method == Method::Get {
        let module_id = parts[1];
        let module = match crud::load_module(conn, &business_id, module_id) {
            Ok(m) => m,
            Err(e) => return json_err(404, &e.to_string()),
        };
        let currency: String = conn
            .query_row("SELECT currency FROM businesses WHERE id = ?1", rusqlite::params![business_id], |r| r.get(0))
            .unwrap_or_else(|_| "USD".to_string());
        return match excel_import::generate_template(&module, &currency) {
            Ok(bytes) => ApiResponse::Xlsx(200, bytes, format!("{module_id}_import_template.xlsx")),
            Err(e) => json_err(500, &e.to_string()),
        };
    }

    // POST /modules/{id}/import-excel {"file_base64": "...", "key_field": "sku"}
    // See excel_import.rs — creates new records or updates matching
    // ones by key_field, same validation as a hand-typed record.
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "import-excel" && *method == Method::Post {
        let module_id = parts[1];
        let module = match crud::load_module(conn, &business_id, module_id) {
            Ok(m) => m,
            Err(e) => return json_err(404, &e.to_string()),
        };
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let file_b64 = match obj.get("file_base64").and_then(Value::as_str) {
            Some(s) => s,
            None => return json_err(400, "'file_base64' is required"),
        };
        // THE BUG THIS FIXES: this used to default to the module's
        // FIRST field, whatever it happened to be, with no regard for
        // whether that field is actually safe to match records on —
        // see excel_import.rs's own `key_field_is_unique` comment for
        // the full explanation and what it broke in practice
        // (Purchasing's first field, `supplier`, isn't unique — many
        // orders share one supplier). Default to the first field the
        // module actually declared `unique: true` instead; when a
        // module has none (purchasing, and any similar append-only-log
        // module), fall back to a value ("id") that deliberately can't
        // match anything real — excel_import::import() only attempts
        // matching at all when the resolved key_field is a genuinely
        // unique field, so this sentinel correctly makes every row on
        // such a module a create, never a silent mismatch onto an
        // unrelated existing record.
        let key_field = obj.get("key_field").and_then(Value::as_str).unwrap_or_else(|| {
            module.fields.iter().find(|f| f.unique).map(|f| f.name.as_str()).unwrap_or("id")
        });
        use base64::Engine;
        let bytes = match base64::engine::general_purpose::STANDARD.decode(file_b64) {
            Ok(b) => b,
            Err(e) => return json_err(400, &format!("invalid base64 file data: {e}")),
        };
        return match excel_import::import(conn, &business_id, &user_id, &module, bytes, key_field) {
            Ok(result) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), module_id, "excel_import",
                    None, Some(&json!({"created": result.created, "updated": result.updated, "error_count": result.errors.len()})));
                ApiResponse::Json(200, json!({"created": result.created, "updated": result.updated, "errors": result.errors}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Point of sale: the real link between Sales and Inventory —
    // see pos.rs for why this is its own module rather than going
    // through the generic create/update endpoints directly. ----
    // ---- Product lookup for the POS screen: /pos/products?search=&limit=
    // Deliberately not crud::list — see pos::lookup_products's own doc
    // comment for why this needs only "sell" (which every cashier
    // already has) rather than "read" (which also opens the door to
    // the full Inventory module, its Reports tab, and Dashboard/
    // Analytics built from that same data).
    if parts.as_slice() == ["pos", "products"] && *method == Method::Get {
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(100);
        return match pos::lookup_products(conn, &business_id, &user_id, q.get("search").map(|s| s.as_str()), limit) {
            Ok(items) => ApiResponse::Json(200, json!({"records": items})),
            Err(e) => crud_error(&e),
        };
    }
    // ---- Low-stock list for the POS screen: /pos/low-stock?limit= —
    // see pos::low_stock_items. Same "sell" permission as the product
    // lookup above — a cashier's own restocking awareness, not a
    // business report.
    if parts.as_slice() == ["pos", "low-stock"] && *method == Method::Get {
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(20);
        return match pos::low_stock_items(conn, &business_id, &user_id, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }
    if parts.as_slice() == ["pos", "checkout"] && *method == Method::Post {
        let req: pos::CheckoutRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid checkout request: {e}")),
        };
        return match pos::checkout(conn, &business_id, &user_id, req) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }
    // ---- Service sale: the same atomicity + customer-tracking
    // guarantee as checkout above, for businesses with no Inventory
    // module (services, consulting) — see pos::create_service_sale. ----
    if parts.as_slice() == ["pos", "service-sale"] && *method == Method::Post {
        let req: pos::ServiceSaleRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid service sale request: {e}")),
        };
        return match pos::create_service_sale(conn, &business_id, &user_id, req) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }
    if parts.len() == 3 && parts[0] == "pos" && parts[1] == "orders" && *method == Method::Get {
        let order_id = parts[2];
        return match pos::get_order(conn, &business_id, order_id) {
            Ok(order) => ApiResponse::Json(200, order),
            Err(e) => json_err(404, &e.to_string()),
        };
    }

    // ---- Refunds: the counterpart to POS checkout — see refund.rs
    // for why this is its own module rather than the generic create
    // endpoint. ----
    if parts.as_slice() == ["sales", "refund"] && *method == Method::Post {
        let req: refund::RefundRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid refund request: {e}")),
        };
        return match refund::process_refund(conn, &business_id, &user_id, req) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Repacking / breaking bulk: see repack.rs. ----
    if parts.as_slice() == ["inventory", "repack"] && *method == Method::Post {
        let req: repack::RepackRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid repack request: {e}")),
        };
        return match repack::repack(conn, &business_id, &user_id, req) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Batch-costed inventory / FEFO: see batches.rs. Route shape
    // matches the spec this implements: GET /inventory/:id/batches,
    // POST /inventory/:id/batches/:batchId/price, GET
    // /inventory/expiring-batches — same "module id first, then the
    // sub-resource path" convention as stocktake's own
    // /inventory/stocktake/:id above. ----
    if let [module_seg, id, "batches"] = parts.as_slice() {
        if *module_seg == "inventory" && *method == Method::Get {
            return match batches::list_batches(conn, &business_id, &user_id, id) {
                Ok(summary) => ApiResponse::Json(200, summary),
                Err(e) => crud_error(&e),
            };
        }
    }
    if let [module_seg, _id, "batches", batch_id, "price"] = parts.as_slice() {
        if *module_seg == "inventory" && *method == Method::Post {
            #[derive(serde::Deserialize)]
            struct PriceBody {
                unit_price: i64,
                #[serde(default)]
                unit_cost: Option<i64>,
            }
            let parsed: PriceBody = match serde_json::from_str(body) {
                Ok(r) => r,
                Err(e) => return json_err(400, &format!("invalid batch price request: {e}")),
            };
            let req = batches::UpdateBatchPriceRequest {
                batch_id: (*batch_id).to_string(),
                unit_price: parsed.unit_price,
                unit_cost: parsed.unit_cost,
            };
            return match batches::update_batch_price(conn, &business_id, &user_id, req) {
                Ok(summary) => ApiResponse::Json(200, summary),
                Err(e) => crud_error(&e),
            };
        }
    }
    // Reports-gated, same reasoning/convention as slow-movers/
    // stock-runway/unpriced-items below — this is the new report
    // decision #7 of the spec adds alongside those three (which
    // themselves stay unchanged by this feature).
    if parts.as_slice() == ["inventory", "expiring-batches"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        // Shop-local day — the same clock checkout uses to decide a
        // batch is expired, so this report and the till always agree.
        let today = crate::batches::local_today();
        let within_days = q.get("within_days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(50);
        return match crate::stock_health::expiring_batches(conn, &business_id, &user_id, &today, within_days, limit) {
            Ok(report) => ApiResponse::Json(200, json!({"items": report.items, "summary": report.summary})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Stock Take: initiate -> count -> close. See stock_take.rs. ----
    if parts.as_slice() == ["inventory", "stocktake", "initiate"] && *method == Method::Post {
        return match stock_take::initiate(conn, &business_id, &user_id) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }
    // Read-only preview of the one-touch expired write-off (same code
    // path, rolled back) — must sit before the generic
    // `inventory/stocktake/<id>` GET below, which would swallow it.
    if parts.as_slice() == ["inventory", "stocktake", "expired-preview"] && *method == Method::Get {
        return match stock_take::write_off_expired(conn, &business_id, &user_id, true) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }
    if parts.as_slice() == ["inventory", "stocktake", "open"] && *method == Method::Get {
        return match stock_take::get_open(conn, &business_id, &user_id) {
            Ok(open) => ApiResponse::Json(200, json!({ "open": open })),
            Err(e) => crud_error(&e),
        };
    }
    if parts.as_slice() == ["inventory", "stocktake", "history"] && *method == Method::Get {
        return match stock_take::list(conn, &business_id, &user_id) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }
    if let [module_seg, "stocktake", id] = parts.as_slice() {
        if *module_seg == "inventory" && *method == Method::Get {
            return match stock_take::get(conn, &business_id, &user_id, id) {
                Ok(summary) => ApiResponse::Json(200, summary),
                Err(e) => crud_error(&e),
            };
        }
    }
    if parts.as_slice() == ["inventory", "stocktake", "write-off-expired"] && *method == Method::Post {
        return match stock_take::write_off_expired(conn, &business_id, &user_id, false) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }
    if parts.as_slice() == ["inventory", "stocktake", "count"] && *method == Method::Post {
        let req: stock_take::RecordCountRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid stock take count request: {e}")),
        };
        return match stock_take::record_count(conn, &business_id, &user_id, req) {
            Ok(()) => ApiResponse::Json(200, json!({ "ok": true })),
            Err(e) => crud_error(&e),
        };
    }
    if let [module_seg, "stocktake", id, "close"] = parts.as_slice() {
        if *module_seg == "inventory" && *method == Method::Post {
            return match stock_take::close(conn, &business_id, &user_id, id) {
                Ok(summary) => ApiResponse::Json(200, summary),
                Err(e) => crud_error(&e),
            };
        }
    }
    if let [module_seg, "stocktake", id, "cancel"] = parts.as_slice() {
        if *module_seg == "inventory" && *method == Method::Post {
            return match stock_take::cancel(conn, &business_id, &user_id, id) {
                Ok(summary) => ApiResponse::Json(200, summary),
                Err(e) => crud_error(&e),
            };
        }
    }

    // ---- Settling a debt/credit: see debt_settlement.rs. Route
    // segment is "debt_credit" (matching the module's own literal id,
    // same convention as "purchasing/receive", "inventory/repack",
    // "sales/refund" above — module id first, action second, no
    // invented hyphenated spelling). ----
    if parts.as_slice() == ["debt_credit", "settle"] && *method == Method::Post {
        let req: debt_settlement::SettleDebtRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid settle request: {e}")),
        };
        return match debt_settlement::settle(conn, &business_id, &user_id, req) {
            Ok(summary) => ApiResponse::Json(200, summary),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Debt & Credit summary widget: paid/unpaid/overdue/due-soon
    // totals for the dashboard-style card at the top of that module's
    // screen — see debt_settlement::summary for why this is computed
    // fresh from the whole table rather than derived from whatever
    // page of records the generic list endpoint already has loaded.
    if parts.as_slice() == ["debt_credit", "summary"] && *method == Method::Get {
        let today = chrono::Utc::now().date_naive().to_string();
        return match debt_settlement::summary(conn, &business_id, &user_id, &today) {
            Ok(summary) => ApiResponse::Json(200, json!(summary)),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Debtor aging (30/60/90): how overdue what's owed to the
    // business is, bucketed. See debt_settlement::aging_buckets — same
    // overdue definition and `today` computation as the summary route
    // just above.
    // ---- Debtor aging (30/60/90): how overdue what's owed to the
    // business is, bucketed. See debt_settlement::aging_buckets — same
    // overdue definition and `today` computation as the summary route
    // just above. Reports-gated (see rbac::require_reports_access) —
    // this is analytics built on top of Debt & Credit data, not the
    // day-to-day "who owes what" lookup DebtSummary.tsx uses
    // elsewhere, which stays governed by plain module `read` only.
    if parts.as_slice() == ["debt_credit", "aging"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let today = chrono::Utc::now().date_naive().to_string();
        return match debt_settlement::aging_buckets(conn, &business_id, &user_id, &today) {
            Ok(aging) => ApiResponse::Json(200, json!(aging)),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Gross profit widget for the main Dashboard — see profit.rs
    // for why this is one direct SQL query against Sales' own
    // `revenue`/`cost_at_sale` columns rather than a join across
    // modules. Reports-gated: only Dashboard.tsx and Reports.tsx ever
    // call this — no operational screen depends on it.
    if parts.as_slice() == ["sales", "profit-summary"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        return match crate::profit::summary(conn, &business_id, &user_id) {
            Ok(summary) => ApiResponse::Json(200, json!(summary)),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Item-level margin: /sales/profit-by-item?limit= — same
    // computation as profit-summary above, just grouped by item_name
    // instead of collapsed to one row. See profit::by_item.
    // Reports-gated, same reasoning as profit-summary above.
    if parts.as_slice() == ["sales", "profit-by-item"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(20);
        return match crate::profit::by_item(conn, &business_id, &user_id, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Category-level margin: /sales/profit-by-category?start=&end=
    // — same computation as profit-summary above, grouped by
    // Inventory's own `category` field instead of collapsed to one row
    // or split by item. See profit::by_category. Reports-gated, same
    // reasoning as profit-summary above. start/end are both optional
    // and, same as build_report's own start/end above, filter on
    // created_at — omit either (or both) for the previous all-time
    // total.
    if parts.as_slice() == ["sales", "profit-by-category"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        return match crate::profit::by_category(
            conn,
            &business_id,
            &user_id,
            q.get("start").map(|s| s.as_str()),
            q.get("end").map(|s| s.as_str()),
        ) {
            Ok(categories) => ApiResponse::Json(200, json!({"categories": categories})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Item margin trend: /sales/profit-trend?period_days=&limit=
    // — "which SKUs are secretly losers." Compares the last
    // period_days to the period_days before that, per item. See
    // profit::by_item_trend. Reports-gated, same reasoning as
    // profit-summary above.
    if parts.as_slice() == ["sales", "profit-trend"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let period_days = q.get("period_days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(20);
        return match crate::profit::by_item_trend(conn, &business_id, &user_id, &today, period_days, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Refund rate by item: /sales/refund-rate?limit= — see
    // refund_analysis.rs. Requires read on both Sales and Refunds, AND
    // (see rbac::require_reports_access) Reports access — this is a
    // quality/analytics signal, not an operational refunds screen.
    if parts.as_slice() == ["sales", "refund-rate"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(20);
        return match crate::refund_analysis::by_item(conn, &business_id, &user_id, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Slow-moving stock: /inventory/slow-movers?days=&limit= —
    // see stock_health.rs. Requires read on both Inventory and Sales,
    // AND Reports access — same reasoning as refund-rate above.
    if parts.as_slice() == ["inventory", "slow-movers"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let days = q.get("days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(20);
        return match crate::stock_health::slow_movers(conn, &business_id, &user_id, &today, days, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Stock runway: /inventory/stock-runway?days=&limit= — days of
    // stock left at recent selling pace. See stock_health::stock_runway.
    // Reports-gated, same reasoning as slow-movers above.
    if parts.as_slice() == ["inventory", "stock-runway"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let days = q.get("days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(15);
        return match crate::stock_health::stock_runway(conn, &business_id, &user_id, &today, days, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Unpriced items: /inventory/unpriced-items?limit= — items
    // with a zero unit_cost, zero unit_price, or both. See
    // stock_health::unpriced_items. Reports-gated, same reasoning as
    // slow-movers/stock-runway above.
    if parts.as_slice() == ["inventory", "unpriced-items"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(50);
        return match crate::stock_health::unpriced_items(conn, &business_id, &user_id, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Zero-cost purchases: /purchasing/zero-cost?limit= —
    // Purchasing order lines recorded with unit_cost = 0. See
    // stock_health::zero_cost_purchases. Reports-gated, same reasoning
    // as unpriced-items above.
    if parts.as_slice() == ["purchasing", "zero-cost"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(50);
        return match crate::stock_health::zero_cost_purchases(conn, &business_id, &user_id, limit) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Rollback: /system/releases — real, published GitHub
    // releases for this app, newest first. Owner-gated inside
    // rollback::list_releases itself (see that module's own doc
    // comment for why this is a require_owner check, not a per-module
    // one) rather than at this route-dispatch level, matching how
    // every sales_patterns endpoint on this page gates itself too.
    if parts.as_slice() == ["system", "releases"] && *method == Method::Get {
        return match crate::rollback::list_releases(conn, &user_id) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Rollback: /system/releases/check?tag= — confirms one chosen
    // tag is actually safe to install (schema compatibility + manifest
    // exists) before the frontend shows its final confirm step. See
    // rollback::check_rollback_target; the actual install still only
    // happens via the rollback_to_manifest Tauri command in lib.rs,
    // using the manifest_url this returns.
    if parts.as_slice() == ["system", "releases", "check"] && *method == Method::Get {
        let q = query_params(url);
        let tag = q.get("tag").cloned().unwrap_or_default();
        return match crate::rollback::check_rollback_target(conn, &user_id, &tag) {
            Ok(check) => ApiResponse::Json(200, json!(check)),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Day-of-week sales pattern: /sales/day-of-week?days=&offset_minutes=
    // — see sales_patterns::day_of_week_pattern. Reports-gated. Same
    // offset_minutes convention as /sales/hour-of-day just below — a
    // weekday boundary is exactly as UTC-sensitive as an hour one.
    if parts.as_slice() == ["sales", "day-of-week"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let days = q.get("days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(90);
        let offset_minutes = q.get("offset_minutes").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        return match crate::sales_patterns::day_of_week_pattern(conn, &business_id, &user_id, &today, days, offset_minutes) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Hour-of-day sales pattern: /sales/hour-of-day?days=&offset_minutes=
    // — see sales_patterns::hour_of_day_pattern. Reports-gated, same
    // as every other sales_patterns endpoint on this page.
    // `offset_minutes` is the caller's real local UTC offset (minutes
    // to ADD to UTC to get local time — the opposite sign from JS's
    // own Date.getTimezoneOffset(); see the frontend call site in
    // api.ts for the conversion) since every created_at in this
    // database is UTC-only — see hour_of_day_pattern's own doc
    // comment for why this can't default away to 0/UTC.
    if parts.as_slice() == ["sales", "hour-of-day"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let days = q.get("days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
        let offset_minutes = q.get("offset_minutes").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        return match crate::sales_patterns::hour_of_day_pattern(conn, &business_id, &user_id, &today, days, offset_minutes) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Monthly sales trend: /sales/monthly-trend?months=&offset_minutes=
    // — see sales_patterns::monthly_trend.
    if parts.as_slice() == ["sales", "monthly-trend"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let months = q.get("months").and_then(|s| s.parse::<i64>().ok()).unwrap_or(12);
        let offset_minutes = q.get("offset_minutes").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        let today = chrono::Utc::now().date_naive().to_string();
        return match crate::sales_patterns::monthly_trend(conn, &business_id, &user_id, &today, months, offset_minutes) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Seasonal (month-of-year) pattern: /sales/seasonal?offset_minutes=
    // — see sales_patterns::seasonal_month_pattern. No days/weeks/months
    // query param: this always looks at this business's ENTIRE sales
    // history, by design — see that function's own doc comment on why
    // a lookback-window parameter wouldn't make sense for a
    // seasonality question the way it does for the trend endpoints
    // above. `offset_minutes` still applies, though — see that
    // function's own doc comment on the month/year boundary.
    if parts.as_slice() == ["sales", "seasonal"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return crud_error(&e); }
        let q = query_params(url);
        let offset_minutes = q.get("offset_minutes").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        return match crate::sales_patterns::seasonal_month_pattern(conn, &business_id, &user_id, offset_minutes) {
            Ok(items) => ApiResponse::Json(200, json!({"items": items})),
            Err(e) => crud_error(&e),
        };
    }

    // ---- "Frequently bought together": /sales/basket-affinity?start=&end=&limit=
    // Read-only aggregation over the same module_sales table and
    // order_id field pos.rs already writes on every checkout — see
    // basket_analysis.rs's own doc comment. `limit` is optional and
    // clamped server-side (see top_pairs), so an invalid or missing
    // value just falls back to the default rather than erroring.
    // Reports-gated, same reasoning as the other analysis endpoints
    // above.
    if parts.as_slice() == ["sales", "basket-affinity"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return json_err(403, &e.to_string()); }
        let q = query_params(url);
        let limit = q.get("limit").and_then(|s| s.parse::<i64>().ok()).unwrap_or(10);
        return match crate::basket_analysis::top_pairs(
            conn, &business_id, &user_id,
            q.get("start").map(|s| s.as_str()),
            q.get("end").map(|s| s.as_str()),
            limit,
        ) {
            Ok(pairs) => ApiResponse::Json(200, json!({"pairs": pairs})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Stock movement trace: the signed, per-item quantity ledger.
    // Owner-only for the same reason the audit log below is.
    // GET /inventory/movements[.xlsx] with optional filters:
    // inventory_record_id, movement_type, user_id, from, to, limit.
    if (parts.as_slice() == ["inventory", "movements"] || parts.as_slice() == ["inventory", "movements.xlsx"])
        && *method == Method::Get
    {
        let want_xlsx = parts[1] == "movements.xlsx";
        let q = query_params(url);
        let filters = stock_movement::MovementFilters {
            inventory_record_id: q.get("inventory_record_id").cloned(),
            movement_type: q.get("movement_type").cloned(),
            user_id: q.get("user_id").cloned(),
            from: q.get("from").cloned(),
            to: q.get("to").cloned(),
            limit: q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(200),
        };
        if want_xlsx {
            return match stock_movement::export_xlsx(conn, &business_id, &user_id, &filters) {
                Ok(bytes) => ApiResponse::Xlsx(200, bytes, "stock_movements.xlsx".to_string()),
                Err(e) => crud_error(&e),
            };
        }
        return match stock_movement::list(conn, &business_id, &user_id, &filters) {
            Ok(data) => ApiResponse::Json(200, data),
            Err(e) => crud_error(&e),
        };
    }

    // ---- Audit log: the actual point of recording all of this is being
    // able to look at it. Owner-only — this is oversight data about
    // what every user in the business has done, not something a Staff
    // account should be able to read about themselves or others.
    //
    // `record_id` filter added alongside the existing `module_id` one —
    // without it there was no way to ask "show me everything that ever
    // happened to THIS item" (e.g. a repack's full history from either
    // the source or the target side, see repack.rs), only "show me
    // everything of this type," which someone would have to scroll
    // through by eye to find one record's history in. Both filters can
    // combine (e.g. module_id=_repack&record_id=<id>).
    //
    // `user_id`, `action` and the `from`/`to` date range were added
    // alongside those two, and the whole filter set is now built
    // dynamically rather than as a fixed list of hand-written SQL
    // variants: the previous four-way match already needed one query
    // per combination, which does not scale past a couple of filters
    // without the variants silently drifting apart from each other.
    // `.xlsx` on the path returns the same rows as a spreadsheet.
    if (parts.as_slice() == ["audit-log"] || parts.as_slice() == ["audit-log.xlsx"]) && *method == Method::Get {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let want_xlsx = parts[0] == "audit-log.xlsx";
        let q = query_params(url);
        let limit: i64 = q.get("limit").and_then(|s| s.parse().ok()).unwrap_or(100).clamp(1, 5000);

        let mut sql = String::from(
            "SELECT id, user_id, module_id, action, record_id, details_json, timestamp
             FROM audit_log WHERE business_id = ?",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(business_id.clone())];
        for (param, column) in [("module_id", "module_id"), ("record_id", "record_id"), ("user_id", "user_id"), ("action", "action")] {
            if let Some(v) = q.get(param) {
                sql.push_str(&format!(" AND {column} = ?"));
                args.push(Box::new(v.clone()));
            }
        }
        if let Some(v) = q.get("from") {
            sql.push_str(" AND timestamp >= ?");
            args.push(Box::new(v.clone()));
        }
        if let Some(v) = q.get("to") {
            // Same end-of-day widening as the movement trace, for the
            // same reason — see stock_movement::widen_to_end_of_day.
            sql.push_str(" AND timestamp <= ?");
            args.push(Box::new(if v.len() == 10 { format!("{v} 23:59:59") } else { v.clone() }));
        }
        sql.push_str(" ORDER BY timestamp DESC, id DESC LIMIT ?");
        args.push(Box::new(limit));

        let mut stmt = match conn.prepare(&sql) { Ok(s) => s, Err(e) => return json_err(500, &e.to_string()) };
        let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "user_id": r.get::<_, Option<String>>(1)?,
                "module_id": r.get::<_, String>(2)?,
                "action": r.get::<_, String>(3)?,
                "record_id": r.get::<_, Option<String>>(4)?,
                "details": r.get::<_, Option<String>>(5)?.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                "timestamp": r.get::<_, String>(6)?,
            }))
        });
        let list = match rows.and_then(|r| r.collect::<rusqlite::Result<Vec<_>>>()) {
            Ok(l) => l,
            Err(e) => return json_err(500, &e.to_string()),
        };

        if want_xlsx {
            let table: Vec<Vec<Value>> = list
                .iter()
                .map(|e| {
                    vec![
                        e["timestamp"].clone(),
                        e["module_id"].clone(),
                        e["action"].clone(),
                        e["record_id"].clone(),
                        e["user_id"].clone(),
                        // The payload shape differs per module, so it is
                        // exported as its raw JSON rather than spread
                        // across columns that would be empty for most rows.
                        json!(e["details"].to_string()),
                    ]
                })
                .collect();
            // No money columns in this particular table (&[] below), so
            // currency is inert here today — but rows_to_xlsx is a
            // shared, general-purpose function, and passing the real
            // value costs one cheap indexed lookup versus leaving a
            // wrong default sitting here for the next caller that adds
            // a money column to copy without noticing it's wrong.
            let currency: String = conn
                .query_row("SELECT currency FROM businesses WHERE id = ?1", rusqlite::params![business_id], |r| r.get(0))
                .unwrap_or_else(|_| "USD".to_string());
            return match xlsx_export::rows_to_xlsx(
                "Audit Log",
                &["When", "Module", "Action", "Record", "User", "Details"],
                &table,
                &[],
                &currency,
            ) {
                Ok(bytes) => ApiResponse::Xlsx(200, bytes, "audit_log.xlsx".to_string()),
                Err(e) => json_err(500, &e.to_string()),
            };
        }
        return ApiResponse::Json(200, json!({"entries": list}));
    }

    // ---- Onboarding wizard: POST /onboarding/setup {"business_type": "retail"} ----
    if parts.as_slice() == ["onboarding", "setup"] && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "body must be JSON with 'business_type'") };
        let business_type = match obj.get("business_type").and_then(Value::as_str) {
            Some(t) => t,
            None => return json_err(400, "'business_type' is required (retail, food, services, manufacturing)"),
        };
        return match onboarding::apply_business_type(conn, &business_id, business_type) {
            Ok(enabled) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_onboarding", "apply_business_type",
                    None, Some(&json!({"business_type": business_type, "enabled_modules": enabled})));
                ApiResponse::Json(200, json!({"enabled_modules": enabled}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Module registry: what a generic frontend needs to render itself ----
    if parts.as_slice() == ["modules"] && *method == Method::Get {
        return match crate::business_panel::list_modules(conn, &business_id) {
            Ok(list) => ApiResponse::Json(200, json!({"modules": list.into_iter().map(|m| json!({
                "id": m.id, "display_name": m.display_name, "enabled": m.enabled
            })).collect::<Vec<_>>()})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "schema" && *method == Method::Get {
        let module_id = parts[1];
        let schema_json: Result<String, _> = conn.query_row(
            "SELECT schema_json FROM modules WHERE business_id = ?1 AND id = ?2 AND enabled = 1",
            rusqlite::params![business_id, module_id],
            |r| r.get(0),
        );
        return match schema_json {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(mut v) => {
                    // `actions` in the raw schema is the module's theoretical
                    // capability list — the same for every business regardless
                    // of who's asking. It is NOT what the current user is
                    // actually permitted to do. Compute that here, per-user,
                    // so the frontend can hide (not just disable-on-click)
                    // actions this specific person doesn't have — a Staff
                    // account was previously shown "+ New"/"Delete" buttons
                    // that would 403 on click, which is a real UX gap: the UI
                    // should never offer an action it already knows will fail.
                    let all_actions = v["actions"].as_array().cloned().unwrap_or_default();
                    let my_permissions: Vec<Value> = all_actions.into_iter()
                        .filter(|a| a.as_str().map(|s| rbac::is_allowed(conn, &user_id, module_id, s).unwrap_or(false)).unwrap_or(false))
                        .collect();
                    v["my_permissions"] = json!(my_permissions);
                    ApiResponse::Json(200, v)
                }
                Err(e) => json_err(500, &e.to_string()),
            },
            Err(_) => json_err(404, &format!("module '{module_id}' is not enabled for this business")),
        };
    }

    // ---- Module CRUD ----
    if parts.len() >= 3 && parts[0] == "modules" && parts[2] == "records" {
        let module_id = parts[1];
        let record_id = parts.get(3).copied();
        return match (method, record_id) {
            (Method::Get, None) => {
                let q = query_params(url);
                match crud::list(conn, &business_id, &user_id, module_id, q.get("search").map(|s| s.as_str()), 50, 0) {
                    Ok(records) => ApiResponse::Json(200, json!({"records": records})),
                    Err(e) => crud_error(&e),
                }
            }
            (Method::Post, None) => match json_body(body) {
                Some(obj) => {
                    // Purchasing is created AND received in one step now
                    // (see receiving::create_and_receive's own doc
                    // comment) — every other module still goes through
                    // the plain generic create.
                    if module_id == "purchasing" {
                        match receiving::create_and_receive(conn, &business_id, &user_id, &obj) {
                            Ok(result) => ApiResponse::Json(201, result),
                            Err(e) => crud_error(&e),
                        }
                    } else {
                        match crud::create(conn, &business_id, &user_id, module_id, &obj) {
                            Ok(id) => ApiResponse::Json(201, json!({"id": id})),
                            Err(e) => crud_error(&e),
                        }
                    }
                }
                None => json_err(400, "body must be a JSON object"),
            },
            (Method::Put, Some(id)) => match json_body(body) {
                Some(obj) => match crud::update(conn, &business_id, &user_id, module_id, id, &obj, false) {
                    Ok(()) => ApiResponse::Json(200, json!({"updated": true})),
                    Err(e) => crud_error(&e),
                },
                None => json_err(400, "body must be a JSON object"),
            },
            (Method::Delete, Some(id)) => match crud::delete(conn, &business_id, &user_id, module_id, id) {
                Ok(()) => ApiResponse::Json(200, json!({"deleted": true})),
                Err(e) => crud_error(&e),
            },
            _ => json_err(404, "not found"),
        };
    }

    // ---- Raw data export: /modules/{id}/export — real .xlsx ----
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "export" && *method == Method::Get {
        let module_id = parts[1];
        // The module's own field definitions are what tell the
        // exporter which columns are money (integer cents) so it can
        // write a proper decimal-formatted currency value instead of
        // a raw, misleading cents integer.
        let module_def = match crud::load_module(conn, &business_id, module_id) {
            Ok(m) => m,
            Err(e) => return json_err(400, &e.to_string()),
        };
        // Same currency lookup excel_import.rs already uses correctly
        // on the way back in — this is the piece records_to_xlsx was
        // previously never given at all, which is why the export side
        // silently assumed 2-decimal-places for every currency.
        let currency: String = conn
            .query_row("SELECT currency FROM businesses WHERE id = ?1", rusqlite::params![business_id], |r| r.get(0))
            .unwrap_or_else(|_| "USD".to_string());
        return match crud::list(conn, &business_id, &user_id, module_id, None, 100000, 0) {
            Ok(records) => match xlsx_export::records_to_xlsx(&records, module_id, &module_def, &currency) {
                Ok(bytes) => {
                    let _ = audit::log(conn, &business_id, Some(&user_id), module_id, "export",
                        None, Some(&json!({"record_count": records.len()})));
                    ApiResponse::Xlsx(200, bytes, format!("{module_id}_export.xlsx"))
                }
                Err(e) => json_err(500, &e.to_string()),
            },
            Err(e) => crud_error(&e),
        };
    }

    // ---- Report (view): /modules/{id}/report?measure=&agg=&dimension=time|category&field=&bucket=&start=&end= ----
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "report" && *method == Method::Get {
        let module_id = parts[1];
        let q = query_params(url);
        return match build_report(conn, &business_id, &user_id, module_id, &q) {
            Ok(points) => ApiResponse::Json(200, json!({"report": points})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Report export: same params, but returns .xlsx ----
    if parts.len() == 4 && parts[0] == "modules" && parts[2] == "report" && parts[3] == "export" && *method == Method::Get {
        let module_id = parts[1];
        let q = query_params(url);
        return match build_report(conn, &business_id, &user_id, module_id, &q) {
            Ok(points) => {
                let measure_label = q.get("measure").cloned().unwrap_or_else(|| "count".to_string());
                match xlsx_export::report_to_xlsx(&points, &measure_label) {
                    Ok(bytes) => {
                        let _ = audit::log(conn, &business_id, Some(&user_id), module_id, "export_report",
                            None, Some(&json!({"measure": measure_label, "point_count": points.len()})));
                        ApiResponse::Xlsx(200, bytes, format!("{module_id}_report.xlsx"))
                    }
                    Err(e) => json_err(500, &e.to_string()),
                }
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- AI context transparency: GET /ai/context — shows exactly what
    // data the assistant would be grounded in, without calling the API.
    // Doubles as a trust feature ("what does the AI see about my business?")
    // and as a way to verify the context builder independent of network
    // access to the Claude API.
    if parts.as_slice() == ["ai", "context"] && *method == Method::Get {
        return match crate::ai_context::build_snapshot(conn, &business_id, &user_id) {
            Ok(snapshot) => ApiResponse::Json(200, snapshot),
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- GET /ai/pulse — the same real, computed "how is my business
    // doing" readout normally attached to an AI chat answer (see
    // business_pulse.rs's own doc comment on why every number in it is
    // deterministic arithmetic over real sales/inventory data, never
    // something narrated from memory). Exposed standalone so the
    // Dashboard can show it without the owner first having to open the
    // AI panel and ask a question — reuses compute() exactly as-is, so
    // this is the same numbers, same RBAC (enforced inside compute()
    // via report::run and ai_context::build_snapshot), same
    // has_data:false degrade path. No new calculation logic here.
    // Reports-gated on top of that (see rbac::require_reports_access) —
    // this standalone Dashboard route only; NOT applied to
    // /ai/sessions/{id}/ask, which still attaches business_pulse to a
    // chat answer regardless of this flag. Narrowing that too was out
    // of scope for this pass — worth a deliberate follow-up if the
    // chat panel should respect the same boundary.
    if parts.as_slice() == ["ai", "pulse"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return json_err(403, &e.to_string()); }
        let pulse = crate::business_pulse::compute(conn, &business_id, &user_id);
        return ApiResponse::Json(200, json!({"business_pulse": pulse}));
    }

    // ---- GET /reports/highlights — one-line Dashboard teasers for
    // the fuller Stock Health and Sales Patterns sections in
    // Reports.tsx. See report_highlights.rs. Reports-gated, same as
    // everything else this feeds from.
    if parts.as_slice() == ["reports", "highlights"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return json_err(403, &e.to_string()); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let offset_minutes = q.get("offset_minutes").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
        let highlights = crate::report_highlights::compute(conn, &business_id, &user_id, &today, offset_minutes);
        return ApiResponse::Json(200, json!(highlights));
    }

    // ---- GET /reports/intelligence?days= — the eight business
    // intelligence areas (Sales, Profitability, Inventory, Customer,
    // Expense, Cash Flow, Performance, Growth) as structured insights.
    // See intelligence.rs. Read-only; Reports-gated like every other
    // analytics route here.
    if parts.as_slice() == ["reports", "intelligence"] && *method == Method::Get {
        if let Err(e) = rbac::require_reports_access(conn, &user_id) { return json_err(403, &e.to_string()); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let days = q.get("days").and_then(|s| s.parse::<i64>().ok()).unwrap_or(30);
        return match crate::intelligence::report(conn, &business_id, &user_id, &today, days) {
            Ok(report) => ApiResponse::Json(200, json!(report)),
            Err(e) => crud_error(&e),
        };
    }

    // ---- AI chat history: sessions. (The actual ask/answer route —
    // POST /ai/sessions/{id}/ask — is handled by handle_ai_ask()
    // above, before serve() ever reaches route() at all; see that
    // function's doc comment for why.) ----
    // GET /ai/sessions — list this user's own conversations, most
    // recently active first.
    if parts.as_slice() == ["ai", "sessions"] && *method == Method::Get {
        return match ai_chat::list_sessions(conn, &business_id, &user_id) {
            Ok(sessions) => ApiResponse::Json(200, json!({"sessions": sessions})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    // POST /ai/sessions — start a new, empty conversation.
    if parts.as_slice() == ["ai", "sessions"] && *method == Method::Post {
        return match ai_chat::create_session(conn, &business_id, &user_id) {
            Ok(id) => ApiResponse::Json(200, json!({"session_id": id})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    // GET /ai/sessions/export.xlsx — every session's every message, in
    // one workbook. Checked before the more general /ai/sessions/{id}
    // routes below so "export.xlsx" is never mistaken for a session id.
    if parts.as_slice() == ["ai", "sessions", "export.xlsx"] && *method == Method::Get {
        return match ai_chat::export_to_xlsx(conn, &business_id, &user_id) {
            Ok(bytes) => ApiResponse::Xlsx(200, bytes, "ai-chat-history.xlsx".to_string()),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    // GET /ai/sessions/{id}/messages — this session's full transcript.
    if parts.len() == 4 && parts[0] == "ai" && parts[1] == "sessions" && parts[3] == "messages" && *method == Method::Get {
        let session_id = parts[2];
        return match ai_chat::get_messages(conn, &business_id, &user_id, session_id) {
            Ok(messages) => ApiResponse::Json(200, json!({"messages": messages})),
            Err(e) => json_err(404, &e.to_string()),
        };
    }
    // POST /ai/sessions/{id}/ask — handled by handle_ai_ask() above,
    // before serve() ever reaches route() at all (see that function's
    // doc comment: the provider call needs the DB lock released
    // across it, which requires managing the lock at a level route()
    // itself doesn't have access to).

    // POST /ai/sessions/{id}/clear — empty this session's messages,
    // keep the session slot itself (see ai_chat::clear_session).
    if parts.len() == 4 && parts[0] == "ai" && parts[1] == "sessions" && parts[3] == "clear" && *method == Method::Post {
        let session_id = parts[2];
        return match ai_chat::clear_session(conn, &business_id, &user_id, session_id) {
            Ok(()) => ApiResponse::Json(200, json!({"cleared": true})),
            Err(e) => json_err(404, &e.to_string()),
        };
    }
    // DELETE /ai/sessions/{id} — remove a conversation from history
    // entirely.
    if parts.len() == 3 && parts[0] == "ai" && parts[1] == "sessions" && *method == Method::Delete {
        let session_id = parts[2];
        return match ai_chat::delete_session(conn, &business_id, &user_id, session_id) {
            Ok(()) => ApiResponse::Json(200, json!({"deleted": true})),
            Err(e) => json_err(404, &e.to_string()),
        };
    }

    // ---- Forecast: /modules/{id}/forecast?measure=&bucket=&method=&window=&alpha= ----
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "forecast" && *method == Method::Get {
        let module_id = parts[1];
        let q = query_params(url);
        let measure = match q.get("measure") { Some(m) => m, None => return json_err(400, "'measure' query param is required") };
        let bucket = q.get("bucket").cloned().unwrap_or_else(|| "month".to_string());
        let result = match q.get("method").map(|s| s.as_str()).unwrap_or("moving_average") {
            "exponential_smoothing" => {
                let alpha: f64 = q.get("alpha").and_then(|s| s.parse().ok()).unwrap_or(0.5);
                forecast::exponential_smoothing_forecast(conn, &business_id, &user_id, module_id, measure, &bucket, alpha)
            }
            _ => {
                let window: usize = q.get("window").and_then(|s| s.parse().ok()).unwrap_or(3);
                forecast::moving_average_forecast(conn, &business_id, &user_id, module_id, measure, &bucket, window)
            }
        };
        return match result {
            Ok(r) => ApiResponse::Json(200, json!(r)),
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Receipts ----
    if parts.len() == 3 && parts[0] == "pos" && parts[1] == "receipt" && *method == Method::Get {
        let order_id = parts[2];
        return match crate::receipt::generate(conn, &business_id, &user_id, order_id) {
            Ok(receipt) => ApiResponse::Json(200, json!(receipt)),
            Err(e) => json_err(404, &e.to_string()),
        };
    }

    // ---- Customers & lifetime value — see customers.rs. Read-only
    // from the HTTP layer on purpose: a customer record is only ever
    // created as a side effect of a real POS checkout, never directly. ----
    if parts.as_slice() == ["customers"] && *method == Method::Get {
        if let Err(e) = rbac::require(conn, &user_id, "sales", "read") { return json_err(403, &e.to_string()); }
        return match crate::customers::list(conn, &business_id) {
            Ok(v) => ApiResponse::Json(200, v),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    // Checked BEFORE the generic /customers/{id} route below, same
    // reason "search" is: a fixed segment must never be parsed as a
    // customer id.
    if parts.as_slice() == ["customers", "at-risk"] && *method == Method::Get {
        if let Err(e) = rbac::require(conn, &user_id, "sales", "read") { return json_err(403, &e.to_string()); }
        let q = query_params(url);
        let today = chrono::Utc::now().date_naive().to_string();
        let risk_multiplier = q.get("multiplier").and_then(|s| s.parse::<f64>().ok()).unwrap_or(1.5);
        return match crate::customers::repeat_purchase_risk(conn, &business_id, &user_id, &today, risk_multiplier) {
            Ok(v) => ApiResponse::Json(200, json!({"customers": v})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    // Checked BEFORE the generic /customers/{id} route below — "search"
    // must never be parsed as a customer id. This is the actual fix
    // for accidental duplicate customers: a cashier can see and click
    // an existing match WHILE typing, rather than the name/phone
    // normalization in customers.rs only reconciling near-duplicates
    // after the fact.
    if parts.as_slice() == ["customers", "search"] && *method == Method::Get {
        if let Err(e) = rbac::require(conn, &user_id, "sales", "read") { return json_err(403, &e.to_string()); }
        let q = query_params(url);
        let query = q.get("q").map(|s| s.as_str()).unwrap_or("");
        return match crate::customers::search(conn, &business_id, query) {
            Ok(v) => ApiResponse::Json(200, json!({"customers": v})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    if parts.len() == 2 && parts[0] == "customers" && *method == Method::Get {
        if let Err(e) = rbac::require(conn, &user_id, "sales", "read") { return json_err(403, &e.to_string()); }
        return match crate::customers::detail(conn, &business_id, parts[1]) {
            Ok(v) => ApiResponse::Json(200, v),
            Err(e) => json_err(404, &e.to_string()),
        };
    }

    // ---- Invoices ----
    if parts.as_slice() == ["invoices"] && *method == Method::Post {
        let req: crate::invoice::CreateInvoiceRequest = match serde_json::from_str(body) {
            Ok(r) => r,
            Err(e) => return json_err(400, &format!("invalid invoice request: {e}")),
        };
        return match crate::invoice::create_invoice(conn, &business_id, &user_id, req) {
            Ok(v) => ApiResponse::Json(201, v),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "invoices" && parts[2] == "send" && *method == Method::Post {
        return match crate::invoice::mark_sent(conn, &business_id, &user_id, parts[1]) {
            Ok(()) => ApiResponse::Json(200, json!({"status": "sent"})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "invoices" && parts[2] == "pay" && *method == Method::Post {
        return match crate::invoice::mark_paid(conn, &business_id, &user_id, parts[1]) {
            Ok(()) => ApiResponse::Json(200, json!({"status": "paid"})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "invoices" && parts[2] == "cancel" && *method == Method::Post {
        return match crate::invoice::mark_cancelled(conn, &business_id, &user_id, parts[1]) {
            Ok(()) => ApiResponse::Json(200, json!({"status": "cancelled"})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.len() == 3 && parts[0] == "invoices" && parts[2] == "refund-status" && *method == Method::Get {
        return match crate::invoice::get_refund_status(conn, &business_id, &user_id, parts[1]) {
            Ok(v) => ApiResponse::Json(200, v),
            Err(e) => json_err(404, &e.to_string()),
        };
    }

    // ---- Business branding (logo + slogan) ----
    if parts.as_slice() == ["business", "branding"] && *method == Method::Get {
        return match crate::business_branding::get_branding(conn, &business_id) {
            Ok(v) => ApiResponse::Json(200, v),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    if parts.as_slice() == ["business", "branding"] && *method == Method::Put {
        if let Err(e) = rbac::require_admin_tier(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let logo_b64 = obj.get("logo_base64").and_then(|v| v.as_str());
        let slogan = obj.get("slogan").and_then(|v| v.as_str());
        let app_data_dir = std::path::PathBuf::from(
            std::env::var("SME_APP_DATA_DIR").unwrap_or_else(|_| "./".to_string())
        );
        return match crate::business_branding::update_branding(conn, &business_id, logo_b64, slogan, &app_data_dir) {
            Ok(path) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_business", "branding_update", None, None);
                ApiResponse::Json(200, json!({"updated": true, "logo_path": path}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    // POST /business/settings {"tax_rate": 16.0} — the flat tax rate
    // used by both pos.rs checkouts and invoice.rs (see their doc
    // comments: "tax_rate is a percentage, e.g. 16.0 meaning 16%").
    // This wires up business_panel::update_branding, which existed and
    // worked correctly but had NO HTTP route calling it at all — every
    // business's tax_rate was permanently stuck at its schema default
    // of 0.0 with no way to ever change it, through the UI or the API.
    // Deliberately owner-gated (not just admin-tier, like branding
    // above) since this directly changes what customers get charged —
    // a higher bar than a logo or slogan warrants.
    //
    // currency is intentionally NOT exposed here even though
    // business_panel::update_branding also accepts it — changing a
    // business's currency after it already has transaction history is
    // a separate, real risk (existing money amounts don't retroactively
    // rescale to a new currency's decimal places) that deserves its own
    // deliberate decision, not a side effect of fixing this tax_rate gap.
    if parts.as_slice() == ["business", "settings"] && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let tax_rate = obj.get("tax_rate").and_then(Value::as_f64);
        if let Some(rate) = tax_rate {
            if !(0.0..=100.0).contains(&rate) {
                return json_err(400, "tax_rate must be between 0 and 100");
            }
        }
        return match crate::business_panel::update_branding(conn, &business_id, None, None, tax_rate) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_business", "settings_update", None, Some(&json!({"tax_rate": tax_rate})));
                ApiResponse::Json(200, json!({"updated": true}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    // ---- Currency exchange ----
    if parts.as_slice() == ["currency", "rates"] && *method == Method::Get {
        let q = query_params(url);
        let base = q.get("base").map(|s| s.as_str()).unwrap_or("USD");
        return match crate::currency::list_rates(conn, base) {
            Ok(rates) => ApiResponse::Json(200, json!({"rates": rates, "stale": crate::currency::rates_stale(conn, base).unwrap_or(true)})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }
    if parts.as_slice() == ["currency", "convert"] && *method == Method::Post {
        let obj = match json_body(body) { Some(o) => o, None => return json_err(400, "invalid body") };
        let from = obj.get("from").and_then(Value::as_str).unwrap_or("USD");
        let to = obj.get("to").and_then(Value::as_str).unwrap_or("USD");
        // Integer minor units (cents) — see money.rs.
        let amount = obj.get("amount").and_then(Value::as_i64).unwrap_or(0);
        return match crate::currency::convert(conn, from, to, amount) {
            Ok(result) => ApiResponse::Json(200, json!({"from": from, "to": to, "amount": amount, "result": result})),
            Err(e) => json_err(400, &e.to_string()),
        };
    }
    if parts.as_slice() == ["currency", "refresh"] && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let q = query_params(url);
        let base = q.get("base").map(|s| s.as_str()).unwrap_or("USD").to_string();
        return match crate::currency::refresh_rates(conn, &base) {
            Ok(()) => ApiResponse::Json(200, json!({"refreshed": true})),
            Err(e) => json_err(500, &e.to_string()),
        };
    }

    // ---- Module registry: what module TYPES exist at all, each
    // flagged with whether this business currently has it enabled.
    // Needed because list_modules() (the plain /modules route above)
    // only ever returns modules this business has enabled at least
    // once — a `modules` table row simply doesn't exist for a module
    // type the business has never touched, so there was previously no
    // way to even discover that, say, "Purchasing" exists as
    // something you *could* turn on if your business type's preset
    // didn't happen to include it. Reads the real modules/*.json
    // files on disk rather than a hardcoded list in either this file
    // or the frontend, so it can never drift out of sync with what
    // module definitions actually ship with the app.
    if parts.as_slice() == ["modules", "available"] && *method == Method::Get {
        // Was `std::fs::read_dir(crate::modules_dir())` — silently
        // returned nothing on Android for the same reason documented on
        // `crate::MODULE_DEFS`. Iterating the embedded registry directly
        // means this list is correct on every platform, and can never
        // drift out of sync with what module definitions actually ship
        // with the app, which was the whole point of reading from a
        // registry instead of a hardcoded list in the first place.
        let enabled_ids: std::collections::HashSet<String> = match crate::business_panel::list_modules(conn, &business_id) {
            Ok(list) => list.into_iter().filter(|m| m.enabled).map(|m| m.id).collect(),
            Err(e) => return json_err(500, &e.to_string()),
        };
        let mut available = Vec::new();
        for (_module_id, raw) in crate::MODULE_DEFS {
            let Ok(module) = crate::module::ModuleDef::from_json_str(raw) else { continue };
            available.push(json!({
                "id": module.id,
                "display_name": module.display_name,
                "enabled": enabled_ids.contains(&module.id),
            }));
        }
        available.sort_by(|a, b| a["display_name"].as_str().unwrap_or("").cmp(b["display_name"].as_str().unwrap_or("")));
        return ApiResponse::Json(200, json!({"modules": available}));
    }

    // ---- Module registry: enable an additional module beyond the
    // business-type preset (e.g. turning on Invoices after setup) ----
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "enable" && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let module_id = parts[1];
        // Was `modules_dir().join(...).exists()` — see crate::MODULE_DEFS
        // for why that silently failed on Android for every module.
        let Some(json) = crate::module_json(module_id) else {
            return json_err(404, &format!("unknown module '{module_id}'"));
        };
        return match crate::business_panel::enable_module(conn, &business_id, json) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_modules", "enable", None, Some(&json!({"module_id": module_id})));
                ApiResponse::Json(200, json!({"enabled": module_id}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    // ---- Module registry: disable a module. Mirrors "enable" above —
    // business_panel::disable_module already existed correctly (soft
    // disable, never drops data) but had no route calling it at all,
    // meaning a business had no actual way to turn a module back off
    // once enabled despite the backend function being fully ready to
    // do it. ----
    if parts.len() == 3 && parts[0] == "modules" && parts[2] == "disable" && *method == Method::Post {
        if let Err(e) = rbac::require_owner(conn, &user_id) { return json_err(403, &e.to_string()); }
        let module_id = parts[1];
        return match crate::business_panel::disable_module(conn, &business_id, module_id) {
            Ok(()) => {
                let _ = audit::log(conn, &business_id, Some(&user_id), "_modules", "disable", None, Some(&json!({"module_id": module_id})));
                ApiResponse::Json(200, json!({"disabled": module_id}))
            }
            Err(e) => json_err(400, &e.to_string()),
        };
    }

    json_err(404, "not found")
}

fn build_report(
    conn: &Connection,
    business_id: &str,
    user_id: &str,
    module_id: &str,
    q: &HashMap<String, String>,
) -> anyhow::Result<Vec<report::ReportPoint>> {
    let agg = q.get("agg").map(|s| s.as_str()).unwrap_or("sum");
    let measure = q.get("measure").map(|s| s.as_str());

    let dimension = match q.get("dimension").map(|s| s.as_str()) {
        Some("time") => {
            let field = q.get("field").map(|s| s.as_str()).unwrap_or("created_at");
            let bucket = report::parse_time_bucket(q.get("bucket").map(|s| s.as_str()).unwrap_or("month"))?;
            Dimension::Time { field, bucket }
        }
        Some("category") => {
            let field = q.get("field").ok_or_else(|| anyhow::anyhow!("'field' is required for dimension=category"))?;
            Dimension::Category { field }
        }
        _ => Dimension::None,
    };

    report::run(
        conn,
        business_id,
        user_id,
        module_id,
        report::ReportQuery {
            measure_field: measure,
            aggregation: agg,
            dimension,
            range_start: q.get("start").map(|s| s.as_str()),
            range_end: q.get("end").map(|s| s.as_str()),
        },
    )
}

fn json_err(status: u16, msg: &str) -> ApiResponse {
    ApiResponse::Json(status, json!({"error": msg}))
}

fn crud_error(e: &anyhow::Error) -> ApiResponse {
    let msg = e.to_string();
    let status = if msg.starts_with(rbac::PERMISSION_DENIED_PREFIX) { 403 } else { 400 };
    ApiResponse::Json(status, json!({"error": msg}))
}

#[cfg(test)]
mod local_access_tests {
    use super::*;

    #[test]
    fn a_busy_port_falls_back_to_a_free_loopback_port() {
        let (_held, port) = bind("127.0.0.1:0").unwrap();
        let (_second, other) = bind(&format!("127.0.0.1:{port}")).unwrap();
        assert_ne!(port, other);
        assert!(other > 0);
        assert!(bind("192.0.2.1:1").is_err(), "only loopback addresses fall back");
    }

    #[test]
    fn cors_is_granted_only_to_this_apps_own_window() {
        assert!(cors_headers(Some("https://evil.example")).is_empty());
        assert!(cors_headers(None).is_empty());
        let granted = cors_headers(Some("http://tauri.localhost"));
        assert_eq!(header_value(&granted, "Access-Control-Allow-Origin").as_deref(), Some("http://tauri.localhost"));
    }
}
