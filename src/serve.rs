//! Mode serveur (`--serve`) : Claude Vision sans fenêtre, qui sert ses écrans
//! à une app web (téléphone, tablette) par le réseau Tailscale.
//!
//! - Un moteur par compte : la bascule Perso / Work est instantanée.
//! - Le téléphone demande des « images » de caractères à sa taille exacte
//!   (`/api/frame`), rendues par le même code que les fenêtres, et les dessine
//!   lui-même dans la palette EGA.
//! - Écoute sur 127.0.0.1 et sur l'adresse Tailscale seulement. Les appels
//!   `/api/*` exigent la clé de `~/.config/claude-vision/serve-key`.
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    io::{Read, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Result};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use serde_json::{json, Value};
use tiny_http::{Header, Request, Response, Server};

use crate::{
    ega::{hex, TRAY_COLORS},
    engine::Engine,
    i18n,
    map::{self, MapState},
    narrow, ui,
    util::now_ms,
};

const DEFAULT_PORT: u16 = 8642;
const INDEX_HTML: &str = include_str!("../web/index.html");
const SW_JS: &str = include_str!("../web/sw.js");
const MANIFEST: &str = include_str!("../web/manifest.webmanifest");
const ICON_192: &[u8] = include_bytes!("../packaging/icon-192.png");
const ICON_512: &[u8] = include_bytes!("../packaging/icon-512.png");

/// État propre à chaque téléphone : sa carte animée par compte.
struct Client {
    maps: HashMap<usize, MapState>,
    seen: Instant,
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn config_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("claude-vision"))
}

/// Clé d'accès : lue dans `serve-key`, ou créée (aléatoire, fichier privé).
fn access_key() -> Result<String> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let dir = config_dir().ok_or_else(|| anyhow!("HOME introuvable"))?;
    let path = dir.join("serve-key");
    if let Ok(k) = std::fs::read_to_string(&path) {
        let k = k.trim().to_string();
        if k.len() >= 16 {
            return Ok(k);
        }
    }
    let mut raw = [0u8; 18];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut raw)?;
    let key: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::create_dir_all(&dir)?;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    writeln!(f, "{key}")?;
    Ok(key)
}

fn tailscale_ip() -> Option<String> {
    let out = std::process::Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    let ip = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    (!ip.is_empty()).then_some(ip)
}

fn tailscale_name() -> Option<String> {
    let out = std::process::Command::new("tailscale").args(["status", "--json"]).output().ok()?;
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(v["Self"]["DNSName"].as_str()?.trim_end_matches('.').to_string())
}

pub fn run(args: &[String]) -> Result<()> {
    let n = crate::accounts::discover().len();
    if n == 0 {
        return Err(anyhow!(i18n::t(
            "Aucun dossier de configuration Claude Code trouvé (~/.claude).",
            "No Claude Code configuration folder found (~/.claude)."
        )));
    }
    let mut engines: Vec<Engine> = (0..n).filter_map(Engine::start_locked).collect();
    for e in &mut engines {
        // sur téléphone : les agents de la session choisie seulement
        e.app.agents_all = false;
    }
    let key = access_key()?;
    let port: u16 = arg(args, "--port").and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let mut binds = vec![format!("127.0.0.1:{port}")];
    match arg(args, "--bind") {
        Some(b) => binds = vec![if b.contains(':') { b } else { format!("{b}:{port}") }],
        None => {
            // Au démarrage de la machine, Tailscale peut ne pas être encore prêt : on l'attend
            // (2 minutes au plus) ; sans lui, on s'arrête pour que le service redémarre plus tard.
            let mut ip = tailscale_ip();
            for _ in 0..60 {
                if ip.is_some() || args.iter().any(|a| a == "--no-tailscale") {
                    break;
                }
                thread::sleep(Duration::from_secs(2));
                ip = tailscale_ip();
            }
            match ip {
                Some(ip) => binds.push(format!("{ip}:{port}")),
                None if args.iter().any(|a| a == "--no-tailscale") => {}
                None => return Err(anyhow!(i18n::t("Tailscale n'est pas prêt", "Tailscale is not ready"))),
            }
        }
    }
    let (tx, rx) = mpsc::channel::<Request>();
    for b in &binds {
        let server = Server::http(b).map_err(|e| anyhow!("{b} : {e}"))?;
        let tx = tx.clone();
        thread::spawn(move || {
            for req in server.incoming_requests() {
                if tx.send(req).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    println!("Claude Vision — {}", i18n::t("serveur prêt", "server ready"));
    for b in &binds {
        println!("  http://{b}/#k={key}");
    }
    if let Some(name) = tailscale_name() {
        println!("  https://{name}/#k={key}   ({})", i18n::t("avec tailscale serve", "with tailscale serve"));
    }

    let mut clients: HashMap<String, Client> = HashMap::new();
    let mut last_update = Instant::now() - Duration::from_secs(1);
    loop {
        let req = rx.recv_timeout(Duration::from_millis(400));
        if last_update.elapsed() >= Duration::from_millis(200) {
            for e in &mut engines {
                e.update();
            }
            last_update = Instant::now();
        }
        match req {
            Ok(r) => handle(r, &key, &mut engines, &mut clients),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        clients.retain(|_, c| c.seen.elapsed() < Duration::from_secs(1800));
    }
    Ok(())
}

// ── HTTP ─────────────────────────────────────────────────────────────────

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("en-tête valide")
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    out.push(v);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(url: &str) -> (String, HashMap<String, String>) {
    let (path, q) = url.split_once('?').unwrap_or((url, ""));
    let params = q
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect();
    (path.to_string(), params)
}

fn send(req: Request, status: u16, ctype: &str, body: Vec<u8>, gzip_ok: bool) {
    let mut headers = vec![header("Content-Type", ctype), header("Cache-Control", "no-store")];
    let body = if gzip_ok && body.len() > 1024 {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        if enc.write_all(&body).is_ok() {
            if let Ok(z) = enc.finish() {
                headers.push(header("Content-Encoding", "gzip"));
                z
            } else {
                body
            }
        } else {
            body
        }
    } else {
        body
    };
    let mut resp = Response::from_data(body).with_status_code(status);
    for h in headers {
        resp.add_header(h);
    }
    let _ = req.respond(resp);
}

fn handle(mut req: Request, key: &str, engines: &mut [Engine], clients: &mut HashMap<String, Client>) {
    let (path, q) = query(req.url());
    let gzip_ok = req
        .headers()
        .iter()
        .any(|h| h.field.equiv("Accept-Encoding") && h.value.as_str().contains("gzip"));
    match path.as_str() {
        "/" | "/index.html" => return send(req, 200, "text/html; charset=utf-8", INDEX_HTML.as_bytes().to_vec(), gzip_ok),
        "/sw.js" => return send(req, 200, "text/javascript; charset=utf-8", SW_JS.as_bytes().to_vec(), false),
        "/manifest.webmanifest" => return send(req, 200, "application/manifest+json", MANIFEST.as_bytes().to_vec(), false),
        "/icon-192.png" => return send(req, 200, "image/png", ICON_192.to_vec(), false),
        "/icon-512.png" => return send(req, 200, "image/png", ICON_512.to_vec(), false),
        _ => {}
    }
    if !path.starts_with("/api/") {
        return send(req, 404, "text/plain", b"404".to_vec(), false);
    }
    if q.get("k").map(|k| k.as_str()) != Some(key) {
        return send(req, 403, "application/json", br#"{"error":"key"}"#.to_vec(), false);
    }
    let cid = q.get("c").cloned().unwrap_or_default();
    let client = clients.entry(cid).or_insert_with(|| Client { maps: HashMap::new(), seen: Instant::now() });
    client.seen = Instant::now();
    let acc = q.get("acc").and_then(|a| a.parse::<usize>().ok()).unwrap_or(0).min(engines.len().saturating_sub(1));

    match path.as_str() {
        "/api/state" => {
            let accounts: Vec<Value> = engines
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let a = &e.app.accounts[i];
                    let sessions: Vec<Value> = e
                        .app
                        .sessions
                        .iter()
                        .map(|s| {
                            json!({
                                "id": s.info.id, "short": s.info.short, "name": s.info.name,
                                "project": s.info.project, "busy": s.info.busy,
                                "model": s.model, "agents": s.agents.len(),
                                "remote": s.info.bridge.as_ref().map(|b| format!("https://claude.ai/code/{b}")),
                                "herdr": s.info.herdr,
                            })
                        })
                        .collect();
                    let default = e.app.sessions.get(default_session(e)).map(|s| s.info.id.clone());
                    json!({
                        "i": i, "label": a.label, "short": a.label.trim_start_matches("Claude "), "default": default,
                        "color": hex(TRAY_COLORS[i % TRAY_COLORS.len()]), "sessions": sessions,
                    })
                })
                .collect();
            let body = json!({ "lang": i18n::code(), "ui": ui_version(), "accounts": accounts }).to_string();
            send(req, 200, "application/json", body.into_bytes(), gzip_ok)
        }
        "/api/frame" => {
            let Some(engine) = engines.get_mut(acc) else {
                return send(req, 404, "application/json", b"{}".to_vec(), false);
            };
            let cols = q.get("cols").and_then(|v| v.parse::<u16>().ok()).unwrap_or(54).clamp(20, 240);
            let rows = q.get("rows").and_then(|v| v.parse::<u16>().ok()).unwrap_or(50).clamp(10, 200);
            select(engine, q.get("sid"));
            // bandeau à la couleur du compte : bleu pour le premier, rouge pour le deuxième
            const ACCENTS: [Color; 6] = [
                crate::ega::BLUE, crate::ega::RED, crate::ega::GREEN,
                crate::ega::CYAN, crate::ega::MAGENTA, crate::ega::BROWN,
            ];
            crate::profile::set_accent(Some(ACCENTS[acc % ACCENTS.len()]));
            let area = Rect::new(0, 0, cols, rows);
            let mut buf = Buffer::empty(area);
            let now = now_ms();
            let tick = (now / 100) as u64;
            if q.get("view").map(|v| v.as_str()) == Some("map") {
                let ms = client.maps.entry(acc).or_default();
                map::draw(&mut buf, area, &engine.app, ms, now, tick);
            } else {
                ui::draw(&mut buf, area, &engine.app, tick);
            }
            let lines = encode(&buf);
            let mut hasher = DefaultHasher::new();
            lines.hash(&mut hasher);
            let h = format!("{:x}", hasher.finish());
            if q.get("h") == Some(&h) {
                return send(req, 200, "application/json", br#"{"same":true}"#.to_vec(), false);
            }
            let body = format!(r#"{{"h":"{h}","cols":{cols},"rows":{rows},"lines":{lines}}}"#);
            send(req, 200, "application/json", body.into_bytes(), gzip_ok)
        }
        "/api/conv" => {
            let Some(engine) = engines.get(acc) else {
                return send(req, 404, "application/json", b"{}".to_vec(), false);
            };
            let sid = q.get("sid").cloned().unwrap_or_default();
            let Some(sess) = engine.app.sessions.iter().find(|s| s.info.id == sid) else {
                return send(req, 404, "application/json", br#"{"error":"session"}"#.to_vec(), false);
            };
            let msgs = sess.transcript_path.as_deref().map(conversation).unwrap_or_default();
            let body = json!({
                "name": sess.info.name, "project": sess.info.project, "busy": sess.info.busy,
                "model": sess.model, "remote": sess.info.bridge.as_ref().map(|b| format!("https://claude.ai/code/{b}")),
                "msgs": msgs,
            })
            .to_string();
            let mut hasher = DefaultHasher::new();
            body.hash(&mut hasher);
            let h = format!("{:x}", hasher.finish());
            if q.get("h") == Some(&h) {
                return send(req, 200, "application/json", br#"{"same":true}"#.to_vec(), false);
            }
            let body = format!(r#"{{"h":"{h}",{}"#, &body[1..]);
            send(req, 200, "application/json", body.into_bytes(), gzip_ok)
        }
        "/api/tap" => {
            let Some(engine) = engines.get_mut(acc) else {
                return send(req, 404, "application/json", b"{}".to_vec(), false);
            };
            let cols = q.get("cols").and_then(|v| v.parse::<u16>().ok()).unwrap_or(54);
            let rows = q.get("rows").and_then(|v| v.parse::<u16>().ok()).unwrap_or(50);
            let col = q.get("col").and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
            let row = q.get("row").and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
            select(engine, q.get("sid"));
            let hit = if cols < 80 {
                narrow::session_at(&engine.app, rows, row)
            } else {
                let m = crossterm::event::MouseEvent {
                    kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                    column: col,
                    row,
                    modifiers: crossterm::event::KeyModifiers::NONE,
                };
                engine.app.on_mouse(m, cols, rows).then_some(engine.app.selected)
            };
            let sid = hit.and_then(|i| engine.app.sessions.get(i)).map(|s| s.info.id.clone());
            send(req, 200, "application/json", json!({ "sid": sid }).to_string().into_bytes(), false)
        }
        "/api/term" | "/api/keys" => {
            let Some(s) = engines.get(acc).and_then(|e| e.app.sessions.iter().find(|s| Some(&s.info.id) == q.get("sid"))) else {
                return send(req, 404, "application/json", br#"{"error":"session"}"#.to_vec(), false);
            };
            let Some(term) = s.info.herdr.clone() else {
                return send(req, 404, "application/json", br#"{"error":"herdr"}"#.to_vec(), false);
            };
            let hs = s.info.herdr_session.clone();
            if path == "/api/keys" {
                // touches nommées : enter, ctrl+enter, esc, up, down, 1…8 (rien d'autre)
                let mut body = String::new();
                let _ = req.as_reader().take(1024).read_to_string(&mut body);
                let keys: Vec<&str> = body.split_whitespace().take(16).collect();
                const OK: [&str; 17] = ["enter", "ctrl+enter", "esc", "up", "down", "left", "right", "tab", "space", "1", "2", "3", "4", "5", "6", "7", "8"];
                if keys.is_empty() || keys.iter().any(|k| !OK.contains(k)) {
                    return send(req, 400, "application/json", br#"{"error":"keys"}"#.to_vec(), false);
                }
                let mut args = vec!["keys", term.as_str()];
                args.extend(keys);
                let body = match run_herdr(hs.as_deref(), &args) {
                    Ok(_) => json!({ "ok": true }),
                    Err(e) => json!({ "error": e }),
                };
                return send(req, 200, "application/json", body.to_string().into_bytes(), false);
            }
            // écran réel du terminal herdr, en couleurs ; la capture prend une fraction de
            // seconde : elle se fait à part pour ne pas bloquer les autres écrans
            let (name, busy, prev) = (s.info.name.clone(), s.info.busy, q.get("h").cloned());
            thread::spawn(move || {
                let body = match herdr_screen(hs.as_deref(), &term) {
                    Ok(lines) => {
                        let lines = lines.to_string();
                        let mut hasher = DefaultHasher::new();
                        (&lines, &name, busy).hash(&mut hasher);
                        let h = format!("{:x}", hasher.finish());
                        if prev.as_ref() == Some(&h) {
                            r#"{"same":true}"#.to_string()
                        } else {
                            format!(r#"{{"h":"{h}","term":{},"name":{},"busy":{busy},"lines":{lines}}}"#, json!(term), json!(name))
                        }
                    }
                    Err(e) => json!({ "error": e }).to_string(),
                };
                send(req, 200, "application/json", body.into_bytes(), gzip_ok)
            });
        }
        "/api/gen" | "/api/file" => {
            // fichiers générés par la session (comme l'onglet Generated de herdr) ; la lecture
            // du transcript et l'envoi d'un fichier se font à part, sans bloquer les autres écrans
            let Some(s) = engines.get(acc).and_then(|e| e.app.sessions.iter().find(|s| Some(&s.info.id) == q.get("sid"))) else {
                return send(req, 404, "application/json", br#"{"error":"session"}"#.to_vec(), false);
            };
            let Some(tp) = s.transcript_path.clone() else {
                return send(req, 200, "application/json", br#"{"h":"0","files":[]}"#.to_vec(), false);
            };
            let (name, cwd, prev) = (s.info.name.clone(), s.info.cwd.clone(), q.get("h").cloned());
            let want = q.get("p").cloned();
            let as_text = q.contains_key("text");
            let is_file = path == "/api/file";
            thread::spawn(move || {
                let files = crate::gen::files(&tp);
                if is_file {
                    // seulement un fichier de la liste : rien d'autre du disque ne sort d'ici
                    let Some(f) = want.and_then(|p| files.into_iter().find(|f| f.path == p)) else {
                        return send(req, 404, "application/json", br#"{"error":"file"}"#.to_vec(), false);
                    };
                    return send_file(req, &f.path, as_text);
                }
                let home = std::env::var("HOME").unwrap_or_default();
                let short = |p: &str| -> String {
                    let p = p.strip_prefix(&format!("{cwd}/")).map(str::to_string).unwrap_or_else(|| p.to_string());
                    match p.strip_prefix(&format!("{home}/")) {
                        Some(r) if !home.is_empty() => format!("~/{r}"),
                        _ => p,
                    }
                };
                let list: Vec<Value> = files
                    .iter()
                    .map(|f| {
                        let rel = short(&f.path);
                        let (dir, base) = rel.rsplit_once('/').unwrap_or(("", &rel));
                        json!({ "p": f.path, "n": base, "d": dir, "at": f.at, "m": f.mtime, "s": f.size,
                                "tool": f.tool, "mime": crate::gen::mime(&f.path) })
                    })
                    .collect();
                let body = json!({ "name": name, "files": list }).to_string();
                let mut hasher = DefaultHasher::new();
                body.hash(&mut hasher);
                let h = format!("{:x}", hasher.finish());
                if prev.as_ref() == Some(&h) {
                    return send(req, 200, "application/json", br#"{"same":true}"#.to_vec(), false);
                }
                let body = format!(r#"{{"h":"{h}",{}"#, &body[1..]);
                send(req, 200, "application/json", body.into_bytes(), gzip_ok)
            });
        }
        "/api/resend" => {
            // renvoyer une image générée à la session, avec un commentaire : l'image passe par
            // le presse-papiers du PC et se colle dans Claude Code (ctrl+v), comme l'annotation
            // de herdr, puis le commentaire est collé et envoyé
            let Some(s) = engines.get(acc).and_then(|e| e.app.sessions.iter().find(|s| Some(&s.info.id) == q.get("sid"))) else {
                return send(req, 404, "application/json", br#"{"error":"session"}"#.to_vec(), false);
            };
            let (Some(term), Some(tp)) = (s.info.herdr.clone(), s.transcript_path.clone()) else {
                return send(req, 404, "application/json", br#"{"error":"herdr"}"#.to_vec(), false);
            };
            let hs = s.info.herdr_session.clone();
            let want = q.get("p").cloned().unwrap_or_default();
            let mut text = String::new();
            if req.as_reader().take(64 * 1024).read_to_string(&mut text).is_err() {
                return send(req, 400, "application/json", br#"{"error":"text"}"#.to_vec(), false);
            }
            thread::spawn(move || {
                let body = match resend_image(hs.as_deref(), &term, &tp, &want, text.trim()) {
                    Ok(()) => json!({ "ok": true, "term": term }),
                    Err(e) => json!({ "error": e }),
                };
                send(req, 200, "application/json", body.to_string().into_bytes(), false)
            });
        }
        "/api/send" => {
            // écrire à une session qui tourne dans herdr : `herdr-core send tXX texte`
            let term = engines
                .get(acc)
                .and_then(|e| e.app.sessions.iter().find(|s| Some(&s.info.id) == q.get("sid")))
                .and_then(|s| s.info.herdr.clone().map(|t| (t, s.info.herdr_session.clone())));
            let Some((term, hs)) = term else {
                return send(req, 404, "application/json", br#"{"error":"herdr"}"#.to_vec(), false);
            };
            let mut text = String::new();
            if req.as_reader().take(64 * 1024).read_to_string(&mut text).is_err() || text.trim().is_empty() {
                return send(req, 400, "application/json", br#"{"error":"text"}"#.to_vec(), false);
            }
            let body = match herdr_send(hs.as_deref(), &term, text.trim_end()) {
                Ok(()) => json!({ "ok": true, "term": term }),
                Err(e) => json!({ "error": e }),
            };
            send(req, 200, "application/json", body.to_string().into_bytes(), false)
        }
        _ => send(req, 404, "application/json", b"{}".to_vec(), false),
    }
}

/// Envoie un fichier généré au téléphone. `as_text` : le début du fichier, en texte
/// (aperçu d'un fichier de code) ; sinon le fichier entier avec son type.
fn send_file(req: Request, path: &str, as_text: bool) {
    const MAX: u64 = 64 * 1024 * 1024;
    const MAX_TEXT: u64 = 200 * 1024;
    let Ok(f) = std::fs::File::open(path) else {
        return send(req, 404, "application/json", br#"{"error":"file"}"#.to_vec(), false);
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    if !as_text && size > MAX {
        return send(req, 413, "application/json", br#"{"error":"size"}"#.to_vec(), false);
    }
    let mut body = Vec::new();
    if f.take(if as_text { MAX_TEXT } else { MAX }).read_to_end(&mut body).is_err() {
        return send(req, 500, "application/json", br#"{"error":"read"}"#.to_vec(), false);
    }
    let ctype = if as_text {
        if body.iter().take(8192).any(|b| *b == 0) {
            return send(req, 415, "application/json", br#"{"error":"binary"}"#.to_vec(), false);
        }
        body = String::from_utf8_lossy(&body).into_owned().into_bytes();
        "text/plain; charset=utf-8"
    } else {
        crate::gen::mime(path)
    };
    let name: String = path.rsplit('/').next().unwrap_or("file").chars().filter(|c| c.is_ascii_graphic() && *c != '"').collect();
    let mut resp = Response::from_data(body)
        .with_header(header("Content-Type", ctype))
        // l'adresse porte la date du fichier (&v=) : le téléphone peut le garder
        .with_header(header("Cache-Control", "private, max-age=86400"))
        .with_header(header("X-Content-Type-Options", "nosniff"))
        .with_header(header("Content-Disposition", &format!("inline; filename=\"{name}\"")));
    if ctype != "application/pdf" {
        // un SVG ou du HTML ouvert seul dans un onglet ne doit rien pouvoir exécuter
        resp.add_header(header("Content-Security-Policy", "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:"));
    }
    let _ = req.respond(resp);
}

/// Rattache l'image `path` (un fichier généré de la session) au message en cours du
/// terminal herdr, puis envoie `text` avec elle.
fn resend_image(hs: Option<&str>, term: &str, transcript: &std::path::Path, path: &str, text: &str) -> Result<(), String> {
    if !crate::gen::files(transcript).iter().any(|f| f.path == path) {
        return Err("fichier inconnu".into());
    }
    let mime = crate::gen::mime(path);
    if !matches!(mime, "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
        return Err("ce format ne se rattache pas (png, jpg, gif, webp seulement)".into());
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    // wl-copy lit l'image puis reste en arrière-plan pour servir le presse-papiers
    let st = std::process::Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("wl-copy : {e}"))?;
    if !st.success() {
        return Err("presse-papiers du PC inaccessible (wl-copy)".into());
    }
    thread::sleep(Duration::from_millis(250));
    run_herdr(hs, &["keys", term, "ctrl+v"])?;
    // Claude Code lit l'image du presse-papiers : on lui laisse le temps de l'attacher
    thread::sleep(Duration::from_millis(1500));
    if text.is_empty() {
        run_herdr(hs, &["keys", term, "enter"]).map(|_| ())
    } else {
        herdr_send(hs, term, text)
    }
}

/// Vise la bonne instance herdr (`HC_SESSION`) ; sans instance, on retire celle qui
/// aurait pu être héritée pour retomber sur l'instance par défaut.
fn herdr_env(mut cmd: std::process::Command, hs: Option<&str>) -> std::process::Command {
    match hs {
        Some(h) => cmd.env("HC_SESSION", h),
        None => cmd.env_remove("HC_SESSION"),
    };
    cmd.env_remove("HC_TERMINAL_SOCKET");
    cmd
}

fn herdr_bin() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".local/bin/herdr-core"))
        .filter(|p| p.exists())
        .unwrap_or_else(|| "herdr-core".into())
}

/// Écran d'un terminal herdr avec ses couleurs : on s'y branche en simple observateur
/// (`attach --observe` : ne tape rien, ne redimensionne rien) dans un pseudo-terminal
/// de sa taille, on garde le premier affichage et on le rejoue dans un émulateur.
/// Résultat : lignes de segments `[texte, couleur, fond, gras]` ("" = couleur par défaut).
fn herdr_screen(hs: Option<&str>, term: &str) -> Result<Value, String> {
    use std::os::unix::process::CommandExt;
    let info: Value = serde_json::from_str(&run_herdr(hs, &["get", term, "--json"])?).map_err(|e| e.to_string())?;
    let cols = info["cols"].as_u64().unwrap_or(120).clamp(20, 500) as u16;
    let rows = info["rows"].as_u64().unwrap_or(40).clamp(5, 300) as u16;
    let cmd = format!(
        "stty cols {cols} rows {rows}; exec '{}' attach --observe '{term}'",
        herdr_bin().display().to_string().replace('\'', "")
    );
    let mut child = herdr_env(std::process::Command::new("script"), hs)
        .args(["-qfec", &cmd, "/dev/null"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("script : {e}"))?;
    let mut out = child.stdout.take().ok_or("script")?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 16384];
        while let Ok(n) = out.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let start = Instant::now();
    let mut bytes = Vec::new();
    // herdr interroge d'abord le terminal (quelques octets), puis dessine ≈ 0,5 s plus tard :
    // on attend le dessin, puis qu'il n'arrive plus rien pendant 200 ms
    loop {
        let wait = Duration::from_millis(if bytes.len() < 2048 { 1500 } else { 200 });
        match rx.recv_timeout(wait) {
            Ok(b) => bytes.extend(b),
            Err(_) => break,
        }
        if start.elapsed() > Duration::from_millis(2500) {
            break;
        }
    }
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.kill();
    let _ = child.wait();
    if bytes.is_empty() {
        return Err("herdr n'a rien affiché".into());
    }
    let mut p = vt100::Parser::new(rows, cols, 0);
    p.process(&bytes);
    let scr = p.screen();
    let mut lines: Vec<Value> = Vec::new();
    for r in 0..rows {
        let mut runs: Vec<(String, String, String, bool)> = Vec::new();
        for c in 0..cols {
            let Some(cell) = scr.cell(r, c) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let (mut fg, mut bg) = (term_color(cell.fgcolor()), term_color(cell.bgcolor()));
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
                if fg.is_empty() {
                    fg = "#000000".into();
                }
                if bg.is_empty() {
                    bg = "#dddddd".into();
                }
            }
            let ch = if cell.has_contents() { cell.contents() } else { " ".into() };
            let bold = cell.bold();
            match runs.last_mut() {
                Some(l) if l.1 == fg && l.2 == bg && l.3 == bold => l.0.push_str(&ch),
                _ => runs.push((ch, fg, bg, bold)),
            }
        }
        // espaces de fin sans fond : inutiles (le téléphone replie les lignes)
        while let Some(l) = runs.last_mut() {
            if !l.2.is_empty() {
                break;
            }
            let t = l.0.trim_end().to_string();
            if t.is_empty() {
                runs.pop();
            } else {
                l.0 = t;
                break;
            }
        }
        lines.push(json!(runs.into_iter().map(|(t, f, b, w)| json!([t, f, b, w])).collect::<Vec<_>>()));
    }
    while lines.last().map(|l| l.as_array().map(|a| a.is_empty()).unwrap_or(true)).unwrap_or(false) {
        lines.pop();
    }
    Ok(Value::Array(lines))
}

/// Couleur de terminal → `#rrggbb` ("" = couleur par défaut de l'écran).
fn term_color(c: vt100::Color) -> String {
    const BASE: [(u8, u8, u8); 16] = [
        (0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16), (36, 114, 200), (188, 63, 188), (17, 168, 205), (229, 229, 229),
        (102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67), (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255),
    ];
    let (r, g, b) = match c {
        vt100::Color::Default => return String::new(),
        vt100::Color::Rgb(r, g, b) => (r, g, b),
        vt100::Color::Idx(i) if i < 16 => BASE[i as usize],
        vt100::Color::Idx(i) if i < 232 => {
            let i = i - 16;
            let v = |x: u8| if x == 0 { 0 } else { 55 + x * 40 };
            (v(i / 36), v((i / 6) % 6), v(i % 6))
        }
        vt100::Color::Idx(i) => {
            let v = 8 + (i - 232) * 10;
            (v, v, v)
        }
    };
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Lance `herdr-core <args>` et rend sa sortie (3 s au plus).
fn run_herdr(hs: Option<&str>, args: &[&str]) -> Result<String, String> {
    let mut child = herdr_env(std::process::Command::new(herdr_bin()), hs)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("herdr-core : {e}"))?;
    let mut out = String::new();
    let mut so = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = so.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                out = reader.join().unwrap_or_default();
                if st.success() {
                    return Ok(out);
                }
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                return Err(err.trim().chars().take(300).collect());
            }
            Ok(None) if start.elapsed() < Duration::from_secs(3) => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out;
                return Err("herdr-core ne répond pas".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Colle `text` dans le terminal herdr et appuie sur Entrée. herdr attend qu'une
/// personne au clavier fasse une pause : on n'attend pas plus de 4 s la fin de la
/// commande (elle continue seule, sans bloquer le serveur).
fn herdr_send(hs: Option<&str>, term: &str, text: &str) -> Result<(), String> {
    let mut child = herdr_env(std::process::Command::new(herdr_bin()), hs)
        .args(["send", term, "--", text])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("herdr-core : {e}"))?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(_)) => {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                return Err(err.trim().chars().take(300).collect());
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Derniers échanges d'une session, lus à la fin de son transcript :
/// `{r: "user" | "claude" | "tool" | "agent", t: horodatage ms, x: texte}`.
fn conversation(path: &std::path::Path) -> Vec<Value> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 600 * 1024;
    const MAX_MSGS: usize = 120;
    const MAX_TEXT: usize = 6000;
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = size.saturating_sub(TAIL);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut raw = Vec::new();
    if f.read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.lines();
    if start > 0 {
        lines.next(); // ligne coupée
    }
    let cap = |s: &str| -> String {
        if s.chars().count() > MAX_TEXT {
            let mut c: String = s.chars().take(MAX_TEXT).collect();
            c.push_str(" …");
            c
        } else {
            s.to_string()
        }
    };
    let mut out: Vec<Value> = Vec::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v["isSidechain"].as_bool() == Some(true) || v["isMeta"].as_bool() == Some(true) {
            continue;
        }
        let ts = v["timestamp"].as_str().and_then(crate::transcript::parse_ts).unwrap_or(0);
        match v["type"].as_str() {
            Some("user") => {
                let content = &v["message"]["content"];
                if content.as_array().map(|a| a.iter().any(|b| b["type"] == "tool_result")).unwrap_or(false) {
                    continue;
                }
                let t = crate::transcript::text_of(content);
                let tt = t.trim();
                if tt.is_empty() {
                    continue;
                }
                if tt.contains("<task-notification>") || tt.starts_with("Another Claude session") || tt.contains("<agent-message") {
                    let clean = crate::transcript::strip_tags(tt);
                    out.push(json!({"r": "agent", "t": ts, "x": crate::util::preview(&clean, 400)}));
                    continue;
                }
                if tt.starts_with('<') || tt.starts_with("[Request interrupted") {
                    continue;
                }
                out.push(json!({"r": "user", "t": ts, "x": cap(&crate::transcript::tidy_prompt(tt))}));
            }
            Some("assistant") => {
                let Some(blocks) = v["message"]["content"].as_array() else { continue };
                for b in blocks {
                    match b["type"].as_str() {
                        Some("text") => {
                            let t = b["text"].as_str().unwrap_or("").trim();
                            if !t.is_empty() {
                                out.push(json!({"r": "claude", "t": ts, "x": cap(t)}));
                            }
                        }
                        Some("tool_use") => {
                            let name = b["name"].as_str().unwrap_or("tool");
                            let input = &b["input"];
                            if name == "Agent" || name == "Task" {
                                let desc = input["description"].as_str().unwrap_or("");
                                let ty = input["subagent_type"].as_str().unwrap_or("agent");
                                out.push(json!({"r": "agent", "t": ts, "x": format!("{ty} · {desc}")}));
                            } else {
                                let note = crate::transcript::tool_note(name, input);
                                out.push(json!({"r": "tool", "t": ts, "x": format!("{} · {}", crate::transcript::short_tool(name), note)}));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let skip = out.len().saturating_sub(MAX_MSGS);
    out.into_iter().skip(skip).collect()
}

/// Session proposée par défaut : la plus active (en cours, avec le plus d'agents au travail).
fn default_session(engine: &Engine) -> usize {
    let now = now_ms();
    engine
        .app
        .sessions
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| {
            let working = s.agents.iter().filter(|a| crate::ui::agent_rank(a, now) < 2).count();
            (s.info.busy, working, s.last_activity_ms)
        })
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// Empreinte de la page servie : le téléphone se recharge quand elle change.
fn ui_version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        let mut h = DefaultHasher::new();
        INDEX_HTML.hash(&mut h);
        format!("{:x}", h.finish())
    })
}

/// Place la sélection du moteur sur la session choisie par le téléphone.
fn select(engine: &mut Engine, sid: Option<&String>) {
    let idx = sid.and_then(|sid| engine.app.sessions.iter().position(|s| &s.info.id == sid));
    engine.app.selected = idx.unwrap_or_else(|| default_session(engine)).min(engine.app.sessions.len().saturating_sub(1));
    engine.app.show_detail = false;
}

fn color_hex(c: Color, default: &str) -> String {
    match c {
        Color::Rgb(r, g, b) => format!("#{r:02X}{g:02X}{b:02X}"),
        Color::Black => "#000000".into(),
        Color::White => "#FFFFFF".into(),
        _ => default.into(),
    }
}

/// Grille → JSON : une liste de lignes, chaque ligne une liste de segments
/// `[texte, couleur, fond]` (un graphème par cellule).
fn encode(buf: &Buffer) -> String {
    let (cols, rows) = (buf.area.width, buf.area.height);
    let mut out = String::with_capacity(cols as usize * rows as usize * 2);
    out.push('[');
    for y in 0..rows {
        if y > 0 {
            out.push(',');
        }
        out.push('[');
        let mut run_text = String::new();
        let mut run_style: Option<(String, String)> = None;
        let mut first = true;
        let flush = |text: &mut String, style: &Option<(String, String)>, out: &mut String, first: &mut bool| {
            if let Some((fg, bg)) = style {
                if !*first {
                    out.push(',');
                }
                *first = false;
                out.push_str(&json!([text, fg, bg]).to_string());
            }
            text.clear();
        };
        for x in 0..cols {
            let Some(cell) = buf.cell((x, y)) else { continue };
            let style = (color_hex(cell.fg, "#AAAAAA"), color_hex(cell.bg, "#000000"));
            if run_style.as_ref() != Some(&style) {
                flush(&mut run_text, &run_style, &mut out, &mut first);
                run_style = Some(style);
            }
            let sym = cell.symbol();
            run_text.push_str(if sym.is_empty() { " " } else { sym });
        }
        flush(&mut run_text, &run_style, &mut out, &mut first);
        out.push(']');
    }
    out.push(']');
    out
}
