//! A small HTTP/1.1 server: static assets plus a JSON API for the UI.
//! One thread per connection is plenty for a desktop UI talking to localhost.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::assets;
use crate::jobs;
use crate::state::AppState;

pub fn serve(listener: TcpListener, state: Arc<AppState>) {
    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let st = state.clone();
                std::thread::spawn(move || {
                    if let Err(e) = handle(stream, st) {
                        let _ = e;
                    }
                });
            }
            Err(_) => continue,
        }
    }
}

fn handle(mut stream: TcpStream, state: Arc<AppState>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    let (status, ctype, payload) = route(&state, &method, &target, &body);
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()?;
    Ok(())
}

fn json_response(value: Value) -> (u16, &'static str, Vec<u8>) {
    (
        200,
        "application/json; charset=utf-8",
        value.to_string().into_bytes(),
    )
}

fn error_response(status: u16, message: &str) -> (u16, &'static str, Vec<u8>) {
    (
        status,
        "application/json; charset=utf-8",
        json!({ "error": message }).to_string().into_bytes(),
    )
}

fn route(
    state: &Arc<AppState>,
    method: &str,
    target: &str,
    body: &[u8],
) -> (u16, &'static str, Vec<u8>) {
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    if method == "GET" && path.starts_with("/api/") {
        return match path {
            "/api/state" => json_response(state.state_json()),
            "/api/probe" => {
                let url = query_param(query, "url").unwrap_or_default();
                match jobs::probe(state, &url) {
                    Ok(p) => json_response(json!({ "ok": true, "probe": p })),
                    Err(e) => json_response(json!({ "ok": false, "error": format!("{e:#}") })),
                }
            }
            _ => error_response(404, "unknown endpoint"),
        };
    }

    if method == "POST" {
        let payload: Value = serde_json::from_slice(body).unwrap_or(json!({}));
        if path == "/api/jobs" {
            let url = payload
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if let Err(e) = jobs::check_url(&url) {
                return error_response(400, &format!("{e:#}"));
            }
            let job = state.add_job(url);
            let auto = state.settings.lock().unwrap().auto_start;
            if auto {
                jobs::start(state, job.id.clone());
            }
            return json_response(json!({ "ok": true, "job": job }));
        }
        if path == "/api/settings" {
            {
                let mut s = state.settings.lock().unwrap();
                if let Some(v) = payload.get("theme").and_then(|v| v.as_str()) {
                    s.theme = v.to_string();
                }
                if let Some(v) = payload.get("concurrency").and_then(|v| v.as_u64()) {
                    s.concurrency = (v as usize).clamp(1, 32);
                }
                if let Some(v) = payload.get("quota_gb").and_then(|v| v.as_u64()) {
                    s.quota_gb = v.clamp(1, 100_000);
                }
                for key in ["keep_parts", "auto_mux", "notify", "auto_start", "reduce_motion", "reduce_transparency", "save_thumbnails"] {
                    if let Some(v) = payload.get(key).and_then(|v| v.as_bool()) {
                        match key {
                            "keep_parts" => s.keep_parts = v,
                            "auto_mux" => s.auto_mux = v,
                            "notify" => s.notify = v,
                            "auto_start" => s.auto_start = v,
                            "reduce_motion" => s.reduce_motion = v,
                            "reduce_transparency" => s.reduce_transparency = v,
                            "save_thumbnails" => s.save_thumbnails = v,
                            _ => {}
                        }
                    }
                }
                if let Some(v) = payload.get("speed_limit").and_then(|v| v.as_u64()) {
                    s.speed_limit = v;
                }
                if let Some(v) = payload.get("language").and_then(|v| v.as_str()) {
                    s.language = v.to_string();
                }
                if let Some(v) = payload.get("font_scale").and_then(|v| v.as_f64()) {
                    s.font_scale = v.clamp(0.85, 1.4);
                }
                if let Some(v) = payload.get("sort").and_then(|v| v.as_str()) {
                    s.sort = v.to_string();
                }
                if let Some(Value::Array(items)) = payload.get("favorites") {
                    s.favorites = items
                        .iter()
                        .filter_map(|v| v.as_str().map(|x| x.to_string()))
                        .collect();
                }
            }
            state.save_settings();
            return json_response(state.state_json());
        }
        if path == "/api/open-folder" {
            jobs::open_in_file_manager(&state.dir);
            return json_response(json!({ "ok": true }));
        }
        if let Some(rest) = path.strip_prefix("/api/jobs/") {
            let mut bits = rest.split('/');
            let id = bits.next().unwrap_or("").to_string();
            let action = bits.next().unwrap_or("");
            let Some(job) = state.job(&id) else {
                return error_response(404, "unknown job");
            };
            match action {
                "pause" => {
                    state.abort(&id);
                    state.update(&id, |j| {
                        j.status = "paused".to_string();
                        j.speed_bps = 0.0;
                        j.paused = true;
                    });
                    return json_response(json!({ "ok": true, "job": state.job(&id) }));
                }
                "resume" => {
                    state.update(&id, |j| {
                        j.status = "queued".to_string();
                        j.error = None;
                        j.paused = false;
                    });
                    jobs::start(state, id.clone());
                    return json_response(json!({ "ok": true, "job": state.job(&id) }));
                }
                "retry" => {
                    state.abort(&id);
                    state.update(&id, |j| {
                        j.status = "queued".to_string();
                        j.error = None;
                        j.bytes_done = 0;
                        j.segments_done = 0;
                        j.sample = None;
                        j.speed_bps = 0.0;
                    });
                    jobs::start(state, id.clone());
                    return json_response(json!({ "ok": true, "job": state.job(&id) }));
                }
                "cancel" => {
                    state.abort(&id);
                    state.update(&id, |j| {
                        j.status = "canceled".to_string();
                        j.speed_bps = 0.0;
                    });
                    return json_response(json!({ "ok": true, "job": state.job(&id) }));
                }
                "favorite" => {
                    let fav = !job.favorite;
                    state.update(&id, |j| j.favorite = fav);
                    {
                        let mut s = state.settings.lock().unwrap();
                        if fav {
                            if !s.favorites.contains(&id) {
                                s.favorites.push(id.clone());
                            }
                        } else {
                            s.favorites.retain(|x| x != &id);
                        }
                    }
                    state.save_settings();
                    return json_response(json!({ "ok": true, "job": state.job(&id) }));
                }
                "delete" => {
                    state.abort(&id);
                    state.remove(&id);
                    return json_response(json!({ "ok": true }));
                }
                _ => return error_response(404, "unknown action"),
            }
        }
        return error_response(404, "unknown endpoint");
    }

    if method == "GET" {
        // Serve the shell with the stored theme already on <html>, so the first
        // paint is the right theme instead of a flash of the default one.
        if path == "/" || path == "/index.html" {
            let theme = state.settings.lock().unwrap().theme.clone();
            let html = assets::INDEX.replace(
                "data-theme=\"cream\"",
                &format!("data-theme=\"{theme}\""),
            );
            return (200, "text/html; charset=utf-8", html.into_bytes());
        }
        if let Some((status, ctype, bytes)) = assets::asset(path) {
            return (status, ctype, bytes.to_vec());
        }
    }
    error_response(404, "not found")
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
